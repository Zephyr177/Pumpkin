use rustc_hash::FxHashMap;
use std::cmp::Reverse;
use std::io::Read;
use std::{env, fs};

use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};
use tracing::warn;
use uuid::Uuid;

const USER_CACHE_PATH: &str = "usercache.json";
const USER_CACHE_MRU_LIMIT: usize = 1000;
const USER_CACHE_MAX_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug)]
pub struct UserCacheEntry {
    pub uuid: Uuid,
    pub name: String,
    expiration_date: OffsetDateTime,
    last_access: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct UserCacheEntryDisk {
    uuid: Uuid,
    name: String,
    expires_on: String,
}

#[derive(Default)]
pub struct UserCache {
    profiles_by_name: FxHashMap<String, UserCacheEntry>,
    profiles_by_uuid: FxHashMap<Uuid, UserCacheEntry>,
    operation_count: u64,
}

impl UserCache {
    fn path() -> std::path::PathBuf {
        env::current_dir()
            .unwrap_or_else(|_| ".".into())
            .join(super::DATA_FOLDER)
            .join(USER_CACHE_PATH)
    }

    #[must_use]
    pub fn load() -> Self {
        Self::from_entries(Self::load_entries())
    }

    fn from_entries(mut loaded: Vec<UserCacheEntry>) -> Self {
        let mut cache = Self::default();
        loaded.reverse();
        for entry in loaded {
            cache.safe_add(entry);
        }
        cache
    }

    pub fn save(&self) {
        self.save_to_path(Self::path());
    }

    fn save_to_path(&self, path: std::path::PathBuf) {
        if let Some(parent) = path.parent()
            && let Err(error) = fs::create_dir_all(parent)
        {
            warn!("Failed to create user cache directory: {error}");
            return;
        }

        let to_save: Vec<UserCacheEntryDisk> = self
            .top_mru_profiles(USER_CACHE_MRU_LIMIT)
            .into_iter()
            .map(|entry| UserCacheEntryDisk {
                uuid: entry.uuid,
                name: entry.name,
                expires_on: format_cache_date(entry.expiration_date),
            })
            .collect();

        let Ok(content) = serde_json::to_string(&to_save) else {
            return;
        };

        if let Err(error) = fs::write(path, content) {
            warn!("Failed to save user cache: {error}");
        }
    }

    pub fn upsert(&mut self, uuid: Uuid, name: String) {
        self.add_internal(uuid, name);
    }

    pub fn get_by_name(&mut self, name: &str) -> Option<UserCacheEntry> {
        let lowercase_name = name.to_ascii_lowercase();
        let mut profile = self.profiles_by_name.get(&lowercase_name).cloned();
        let mut needs_save = false;

        if let Some(entry) = &profile
            && is_expired(entry.expiration_date)
        {
            self.remove_uuid(entry.uuid);
            needs_save = true;
            profile = None;
        }

        if let Some(mut entry) = profile {
            entry.last_access = self.next_operation();
            self.profiles_by_name
                .insert(entry.name.to_ascii_lowercase(), entry.clone());
            self.profiles_by_uuid.insert(entry.uuid, entry.clone());
            return Some(entry);
        }

        if needs_save {
            self.save();
        }

        None
    }

    pub fn get_by_uuid(&mut self, uuid: Uuid) -> Option<UserCacheEntry> {
        self.get_by_uuid_with(uuid, Self::save)
    }

    fn get_by_uuid_with(
        &mut self,
        uuid: Uuid,
        on_expired: impl FnOnce(&Self),
    ) -> Option<UserCacheEntry> {
        let mut entry = self.profiles_by_uuid.get(&uuid).cloned()?;
        if is_expired(entry.expiration_date) {
            self.remove_uuid(uuid);
            on_expired(self);
            return None;
        }
        entry.last_access = self.next_operation();
        self.profiles_by_name
            .insert(entry.name.to_ascii_lowercase(), entry.clone());
        self.profiles_by_uuid.insert(entry.uuid, entry.clone());
        Some(entry)
    }

    fn add_internal(&mut self, uuid: Uuid, name: String) -> UserCacheEntry {
        let expiration_date = one_month_from_now();
        let entry = UserCacheEntry {
            uuid,
            name,
            expiration_date,
            last_access: 0,
        };

        self.safe_add(entry.clone());
        self.save();
        entry
    }

    fn safe_add(&mut self, mut entry: UserCacheEntry) {
        self.remove_expired();
        if is_expired(entry.expiration_date) {
            return;
        }

        if let Some(existing) = self.profiles_by_uuid.get(&entry.uuid) {
            let existing_name = existing.name.to_ascii_lowercase();
            self.profiles_by_name.remove(&existing_name);
        }
        self.profiles_by_uuid.remove(&entry.uuid);

        let lowercase_name = entry.name.to_ascii_lowercase();
        if let Some(existing) = self.profiles_by_name.remove(&lowercase_name) {
            self.profiles_by_uuid.remove(&existing.uuid);
        }

        entry.last_access = self.next_operation();
        self.profiles_by_name.insert(lowercase_name, entry.clone());
        self.profiles_by_uuid.insert(entry.uuid, entry);
        self.evict_to_limit();
    }

    fn remove_uuid(&mut self, uuid: Uuid) {
        if let Some(entry) = self.profiles_by_uuid.remove(&uuid) {
            let lowercase_name = entry.name.to_ascii_lowercase();
            if self
                .profiles_by_name
                .get(&lowercase_name)
                .is_some_and(|name_entry| name_entry.uuid == uuid)
            {
                self.profiles_by_name.remove(&lowercase_name);
            }
        }
    }

    fn remove_expired(&mut self) {
        let expired: Vec<Uuid> = self
            .profiles_by_uuid
            .iter()
            .filter_map(|(uuid, entry)| is_expired(entry.expiration_date).then_some(*uuid))
            .collect();
        for uuid in expired {
            self.remove_uuid(uuid);
        }
    }

    fn evict_to_limit(&mut self) {
        while self.profiles_by_uuid.len() > USER_CACHE_MRU_LIMIT {
            let Some(uuid) = self
                .profiles_by_uuid
                .iter()
                .min_by_key(|(_, entry)| entry.last_access)
                .map(|(uuid, _)| *uuid)
            else {
                break;
            };
            self.remove_uuid(uuid);
        }
    }

    #[allow(clippy::missing_const_for_fn)]
    fn next_operation(&mut self) -> u64 {
        self.operation_count += 1;
        self.operation_count
    }

    fn top_mru_profiles(&self, limit: usize) -> Vec<UserCacheEntry> {
        let mut entries: Vec<UserCacheEntry> = self.profiles_by_uuid.values().cloned().collect();
        entries.sort_by_key(|entry| Reverse(entry.last_access));
        entries.truncate(limit);
        entries
    }

    fn load_entries() -> Vec<UserCacheEntry> {
        let Ok(file) = fs::File::open(Self::path()) else {
            return Vec::new();
        };
        Self::load_entries_from_reader(file)
    }

    fn load_entries_from_reader(reader: impl Read) -> Vec<UserCacheEntry> {
        let mut raw = Vec::with_capacity(USER_CACHE_MAX_BYTES + 1);
        let mut reader = reader.take((USER_CACHE_MAX_BYTES + 1) as u64);
        if reader.read_to_end(&mut raw).is_err() || raw.len() > USER_CACHE_MAX_BYTES {
            return Vec::new();
        }

        let Ok(json) = serde_json::from_slice::<serde_json::Value>(&raw) else {
            return Vec::new();
        };

        let Some(array) = json.as_array() else {
            return Vec::new();
        };

        let mut entries = Vec::new();
        for element in array {
            let Some(object) = element.as_object() else {
                continue;
            };

            let Some(name) = object.get("name").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(uuid_raw) = object.get("uuid").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(expires_on) = object.get("expiresOn").and_then(serde_json::Value::as_str)
            else {
                continue;
            };

            let Ok(uuid) = Uuid::parse_str(uuid_raw) else {
                continue;
            };

            let Ok(expiration_date) = OffsetDateTime::parse(expires_on, &Rfc3339) else {
                continue;
            };

            entries.push(UserCacheEntry {
                uuid,
                name: name.to_string(),
                expiration_date,
                last_access: 0,
            });
        }

        entries
    }
}

fn format_cache_date(date: OffsetDateTime) -> String {
    date.format(&Rfc3339).unwrap_or_default()
}

fn is_expired(expiration_date: OffsetDateTime) -> bool {
    OffsetDateTime::now_utc() >= expiration_date
}

fn one_month_from_now() -> OffsetDateTime {
    OffsetDateTime::now_utc() + Duration::days(30)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(uuid: Uuid, name: &str, expiration_date: OffsetDateTime) -> UserCacheEntry {
        UserCacheEntry {
            uuid,
            name: name.to_string(),
            expiration_date,
            last_access: 0,
        }
    }

    #[test]
    fn repeated_upserts_keep_both_indexes_within_the_mru_limit() {
        let mut cache = UserCache::default();
        for index in 0..(USER_CACHE_MRU_LIMIT + 50) {
            cache.safe_add(entry(
                Uuid::from_u128(index as u128 + 1),
                &format!("player{index}"),
                one_month_from_now(),
            ));
        }

        assert_eq!(cache.profiles_by_uuid.len(), USER_CACHE_MRU_LIMIT);
        assert_eq!(cache.profiles_by_name.len(), USER_CACHE_MRU_LIMIT);
        assert!(cache.get_by_uuid(Uuid::from_u128(1)).is_none());
        assert!(
            cache
                .get_by_uuid(Uuid::from_u128((USER_CACHE_MRU_LIMIT + 50) as u128))
                .is_some()
        );
    }

    #[test]
    fn changing_a_uuid_name_removes_the_old_name_alias() {
        let mut cache = UserCache::default();
        let uuid = Uuid::from_u128(1);
        cache.safe_add(entry(uuid, "old-name", one_month_from_now()));
        cache.safe_add(entry(uuid, "new-name", one_month_from_now()));

        assert!(cache.get_by_name("old-name").is_none());
        assert_eq!(cache.get_by_name("new-name").unwrap().uuid, uuid);
        assert_eq!(cache.profiles_by_name.len(), 1);
        assert_eq!(cache.profiles_by_uuid.len(), 1);
    }

    #[test]
    fn loading_skips_expired_profiles_without_consuming_the_mru_limit() {
        let expired_uuid = Uuid::from_u128(1);
        let current_uuid = Uuid::from_u128(2);
        let mut cache = UserCache::from_entries(vec![
            entry(
                expired_uuid,
                "expired",
                OffsetDateTime::now_utc() - Duration::seconds(1),
            ),
            entry(current_uuid, "current", one_month_from_now()),
        ]);

        assert_eq!(cache.profiles_by_uuid.len(), 1);
        assert_eq!(cache.profiles_by_name.len(), 1);
        assert!(cache.get_by_uuid(expired_uuid).is_none());
        assert!(cache.get_by_uuid(current_uuid).is_some());
    }

    #[test]
    fn expired_uuid_lookup_removes_both_indexes_and_saves_cleanup() {
        let mut cache = UserCache::default();
        let uuid = Uuid::from_u128(1);
        let expired = entry(
            uuid,
            "expired",
            OffsetDateTime::now_utc() - Duration::seconds(1),
        );
        cache
            .profiles_by_name
            .insert(expired.name.to_ascii_lowercase(), expired.clone());
        cache.profiles_by_uuid.insert(uuid, expired);
        let path = std::env::temp_dir().join(format!(
            "pumpkin-usercache-{}-{}.json",
            std::process::id(),
            OffsetDateTime::now_utc().unix_timestamp_nanos(),
        ));

        assert!(
            cache
                .get_by_uuid_with(uuid, |cache| cache.save_to_path(path.clone()))
                .is_none()
        );
        assert!(cache.profiles_by_name.is_empty());
        assert!(cache.profiles_by_uuid.is_empty());
        let saved = fs::read_to_string(&path).expect("expired lookup should save cleanup");
        assert_eq!(
            serde_json::from_str::<Vec<UserCacheEntryDisk>>(&saved)
                .unwrap()
                .len(),
            0
        );
        fs::remove_file(path).expect("test cache file should be removed");
    }

    #[test]
    fn oversized_cache_input_is_rejected_before_parsing() {
        let entry = UserCacheEntryDisk {
            uuid: Uuid::from_u128(1),
            name: "player".to_string(),
            expires_on: format_cache_date(one_month_from_now()),
        };
        let valid_json = serde_json::to_vec(&[entry]).unwrap();
        let padding_len = USER_CACHE_MAX_BYTES + 1 - valid_json.len();
        let mut oversized = vec![b' '; padding_len];
        oversized.extend_from_slice(&valid_json);

        assert_eq!(
            serde_json::from_slice::<Vec<UserCacheEntryDisk>>(&oversized)
                .unwrap()
                .len(),
            1
        );
        assert!(UserCache::load_entries_from_reader(std::io::Cursor::new(oversized)).is_empty());
    }
}
