#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(clippy::significant_drop_in_scrutinee)]
// Not warn event sending macros
#![allow(unused_labels, deprecated)]

pub mod args;
pub mod concurrent_store;
pub mod logging;
pub mod plugin;
pub mod scheduler;
pub mod signature;
pub mod state;

/// Resolves a WIT damage enum while preserving the unchanged host identity.
/// WIT cannot distinguish an unchanged fallback from an explicit change to the same enum value.
pub fn resolved_damage_type_after_wit_event(
    original: pumpkin_data::damage_type::ResolvedDamageType,
    unchanged: bool,
    returned: pumpkin_data::damage::DamageType,
) -> pumpkin_data::damage_type::ResolvedDamageType {
    if unchanged {
        original
    } else {
        pumpkin_data::damage_type::ResolvedDamageType::vanilla(returned)
    }
}

/// Converts an owned damage type to the shared closed WIT damage enum.
#[macro_export]
macro_rules! resolved_damage_type_to_wit {
    ($damage_type:expr, $wit_type:ident) => {{
        let resolved_damage_type = $damage_type;
        if resolved_damage_type.custom_identity().is_some() {
            $wit_type::Generic
        } else {
            match resolved_damage_type.damage_type.id {
                0 => $wit_type::Arrow,
                1 => $wit_type::BadRespawnPoint,
                2 => $wit_type::Cactus,
                3 => $wit_type::Campfire,
                4 => $wit_type::Cramming,
                5 => $wit_type::DragonBreath,
                6 => $wit_type::Drown,
                7 => $wit_type::DryOut,
                8 => $wit_type::EnderPearl,
                9 => $wit_type::Explosion,
                10 => $wit_type::Fall,
                11 => $wit_type::FallingAnvil,
                12 => $wit_type::FallingBlock,
                13 => $wit_type::FallingStalactite,
                14 => $wit_type::Fireball,
                15 => $wit_type::Fireworks,
                16 => $wit_type::FlyIntoWall,
                17 => $wit_type::Freeze,
                18 => $wit_type::Generic,
                19 => $wit_type::GenericKill,
                20 => $wit_type::HotFloor,
                21 => $wit_type::InFire,
                22 => $wit_type::InWall,
                23 => $wit_type::IndirectMagic,
                24 => $wit_type::Lava,
                25 => $wit_type::LightningBolt,
                26 => $wit_type::MaceSmash,
                27 => $wit_type::Magic,
                28 => $wit_type::MobAttack,
                29 => $wit_type::MobAttackNoAggro,
                30 => $wit_type::MobProjectile,
                31 => $wit_type::OnFire,
                32 => $wit_type::OutOfWorld,
                33 => $wit_type::OutsideBorder,
                34 => $wit_type::PlayerAttack,
                35 => $wit_type::PlayerExplosion,
                36 => $wit_type::SonicBoom,
                37 => $wit_type::Spear,
                38 => $wit_type::Spit,
                39 => $wit_type::Stalagmite,
                40 => $wit_type::Starve,
                41 => $wit_type::Sting,
                42 => $wit_type::SulfurCubeHot,
                43 => $wit_type::SweetBerryBush,
                44 => $wit_type::Thorns,
                45 => $wit_type::Thrown,
                46 => $wit_type::Trident,
                47 => $wit_type::UnattributedFireball,
                48 => $wit_type::WindCharge,
                49 => $wit_type::Wither,
                50 => $wit_type::WitherSkull,
                _ => $wit_type::Generic,
            }
        }
    }};
}

#[cfg(test)]
mod damage_type_tests {
    use super::resolved_damage_type_after_wit_event;
    use pumpkin_data::damage::DamageType;
    use pumpkin_data::damage_type::ResolvedDamageType;

    #[test]
    fn keeps_custom_identity_only_when_wit_representation_is_unchanged() {
        let original = ResolvedDamageType::custom(
            DamageType::GENERIC,
            "custom:bleed",
            "bleed",
        );
        let unchanged = resolved_damage_type_after_wit_event(
            original.clone(),
            true,
            DamageType::GENERIC,
        );
        assert_eq!(unchanged.resource_id(), Some("custom:bleed"));
        assert_eq!(unchanged.message_id(), "bleed");

        let changed = resolved_damage_type_after_wit_event(
            original,
            false,
            DamageType::ARROW,
        );
        assert_eq!(changed.resource_id(), None);
        assert_eq!(changed.message_id(), "arrow");
    }
}
