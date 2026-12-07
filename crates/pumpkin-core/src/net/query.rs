use std::{
    ffi::{CString, NulError},
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use pumpkin_protocol::query::{
    CBasicStatus, CFullStatus, CHandshake, PacketType, RawQueryPacket, SHandshake, SStatusRequest,
};
use pumpkin_util::text::{TextComponent, color::NamedColor};
use pumpkin_world::CURRENT_MC_VERSION;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use rand::RngExt;
use tokio::{net::UdpSocket, sync::Semaphore};
use tracing::{error, info};

use crate::server::Server;

pub async fn start_query_handler(server: Arc<Server>, query_addr: SocketAddr) {
    let Ok(socket) = UdpSocket::bind(query_addr).await else {
        error!("Unable to bind query UDP socket");
        return;
    };
    let socket = Arc::new(socket);

    // The secret stays local to this handler; challenges are verified without retained client state.
    let challenge_secret = rand::rng().random::<[u8; 32]>();
    let packet_tasks = Arc::new(Semaphore::new(MAX_QUERY_PACKET_TASKS));

    if let Ok(local_addr) = socket.local_addr() {
        info!(
            "Server query running on port {}",
            TextComponent::text(format!("{}", local_addr.port()))
                .color_named(NamedColor::DarkBlue)
                .to_pretty_console()
        );
    }

    loop {
        let mut buf = vec![0; 1024];

        let recv_result = tokio::select! {
            result = socket.recv_from(&mut buf) => Some(result),
            () = server.stop_token.cancelled() => None,
        };

        let Some(Ok((length, addr))) = recv_result else {
            break;
        };

        buf.truncate(length);
        let Ok(permit) = packet_tasks.clone().try_acquire_owned() else {
            continue;
        };
        let server = server.clone();
        let socket = socket.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(err) = handle_packet(
                buf,
                challenge_secret,
                server,
                socket,
                addr,
                query_addr,
            )
            .await
            {
                error!("Interior 0 bytes found! Cannot encode query response! {err}");
            }
        });
    }
}


const MAX_QUERY_PACKET_TASKS: usize = 128;

const CHALLENGE_TTL: u64 = 30;

fn make_challenge_token(secret: &[u8; 32], address: SocketAddr, issued_at: u64) -> Option<i32> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).ok()?;
    match address.ip() {
        IpAddr::V4(ip) => {
            mac.update(&[4]);
            mac.update(&ip.octets());
        }
        IpAddr::V6(ip) => {
            mac.update(&[6]);
            mac.update(&ip.octets());
        }
    }
    mac.update(&address.port().to_be_bytes());
    mac.update(&issued_at.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    Some((i32::from_be_bytes(digest[..4].try_into().ok()?) & i32::MAX).max(1))
}

fn valid_challenge_token(
    token: i32,
    address: SocketAddr,
    secret: &[u8; 32],
    now: u64,
) -> bool {
    (0..CHALLENGE_TTL).any(|age| {
        make_challenge_token(secret, address, now.saturating_sub(age)) == Some(token)
    })
}

fn unix_time_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

// The only errors that are thrown are because of a null terminator in a CString
// since those errors need to be corrected by server owner
#[expect(clippy::too_many_lines)]
#[inline]
async fn handle_packet(
    buf: Vec<u8>,
    challenge_secret: [u8; 32],
    server: Arc<Server>,
    socket: Arc<UdpSocket>,
    addr: SocketAddr,
    bound_addr: SocketAddr,
) -> Result<(), NulError> {
    if let Ok(mut raw_packet) = RawQueryPacket::decode(buf).await {
        match raw_packet.packet_type {
            PacketType::Handshake => {
                if let Ok(packet) = SHandshake::decode(&mut raw_packet).await {
                    if let Some(challenge_token) = make_challenge_token(
                        &challenge_secret,
                        addr,
                        unix_time_seconds(),
                    ) {
                        let response = CHandshake {
                            session_id: packet.session_id,
                            challenge_token,
                        };
                        if let Some(encoded) = response.encode() {
                            let _ = socket.send_to(encoded.as_slice(), addr).await;
                        }
                    }
                }
            }
            PacketType::Status => {
                if let Ok(packet) = SStatusRequest::decode(&mut raw_packet).await
                    && valid_challenge_token(
                        packet.challenge_token,
                        addr,
                        &challenge_secret,
                        unix_time_seconds(),
                    )
                {
                    if packet.is_full_request {
                        // Get 4 players
                        let mut players: Vec<CString> = Vec::new();
                        for world in server.worlds.load().iter() {
                            let mut world_players = world
                                .players
                                .load()
                                // Although there is no documented limit, we will limit to 4 players
                                .iter()
                                .take(4 - players.len())
                                .filter_map(|player| {
                                    CString::new(player.gameprofile.name.as_str()).ok()
                                })
                                .collect::<Vec<_>>();

                            players.append(&mut world_players); // Append players from this world

                            if players.len() >= 4 {
                                break; // Stop if we've collected 4 players
                            }
                        }

                        let plugins = server
                            .plugin_manager
                            .active_plugins()
                            .into_iter()
                            .map(|meta| meta.name)
                            .reduce(|acc, name| format!("{acc}, {name}"))
                            .unwrap_or_default();

                        let response = CFullStatus {
                            session_id: packet.session_id,
                            hostname: CString::new(
                                server.advanced_config.networking.java.motd.as_str(),
                            )?,
                            version: CString::new(CURRENT_MC_VERSION)?,
                            plugins: CString::new(plugins)?,
                            map: CString::new(
                                server
                                    .worlds
                                    .load()
                                    .first()
                                    .map_or("world", |w| w.get_world_name()),
                            )?,
                            num_players: server.get_player_count(),
                            max_players: server.advanced_config.networking.java.max_players
                                as usize,
                            host_port: bound_addr.port(),
                            host_ip: CString::new(bound_addr.ip().to_string())?,
                            players,
                        };

                        if let Some(encoded) = response.encode() {
                            let _ = socket.send_to(encoded.as_slice(), addr).await;
                        }
                    } else {
                        let response = CBasicStatus {
                            session_id: packet.session_id,
                            motd: CString::new(
                                server.advanced_config.networking.java.motd.as_str(),
                            )?,
                            map: CString::new(
                                server
                                    .worlds
                                    .load()
                                    .first()
                                    .map_or("world", |w| w.get_world_name()),
                            )?,
                            num_players: server.get_player_count(),
                            max_players: server.advanced_config.networking.java.max_players
                                as usize,
                            host_port: bound_addr.port(),
                            host_ip: CString::new(bound_addr.ip().to_string())?,
                        };

                        if let Some(encoded) = response.encode() {
                            let _ = socket.send_to(encoded.as_slice(), addr).await;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_QUERY_PACKET_TASKS, make_challenge_token, valid_challenge_token,
    };
    use std::{net::SocketAddr, sync::Arc};
    use tokio::sync::Semaphore;

    #[test]
    fn stateless_challenges_bind_address_secret_and_expiration_window() {
        let secret = [0x5a; 32];
        let address: SocketAddr = "127.0.0.1:25565".parse().unwrap();
        let other_address: SocketAddr = "127.0.0.2:25565".parse().unwrap();
        let token = make_challenge_token(&secret, address, 1_000).unwrap();

        assert!(valid_challenge_token(token, address, &secret, 1_029));
        assert!(!valid_challenge_token(token, address, &secret, 1_030));
        assert!(!valid_challenge_token(token, other_address, &secret, 1_000));
        assert!(!valid_challenge_token(token, address, &[0xa5; 32], 1_000));
    }

    #[test]
    fn query_packet_task_admission_stays_bounded() {
        let permits = Arc::new(Semaphore::new(MAX_QUERY_PACKET_TASKS));
        let active: Vec<_> = (0..MAX_QUERY_PACKET_TASKS)
            .map(|_| permits.clone().try_acquire_owned().unwrap())
            .collect();

        assert!(permits.clone().try_acquire_owned().is_err());
        drop(active);
        assert!(permits.try_acquire_owned().is_ok());
    }
}
