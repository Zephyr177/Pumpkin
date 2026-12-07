use std::sync::Arc;

use crate::damage::DamageType;

/// A damage type whose datapack identity remains valid across registry reloads.
#[derive(Clone, Debug)]
pub struct ResolvedDamageType {
    pub damage_type: DamageType,
    custom: Option<Arc<CustomDamageTypeIdentity>>,
}

/// The resource and translation IDs for a datapack-defined damage type.
#[derive(Debug)]
pub struct CustomDamageTypeIdentity {
    resource_id: Arc<str>,
    message_id: Arc<str>,
}

impl ResolvedDamageType {
    #[must_use]
    pub const fn vanilla(damage_type: DamageType) -> Self {
        Self {
            damage_type,
            custom: None,
        }
    }

    #[must_use]
    pub fn custom(
        damage_type: DamageType,
        resource_id: impl Into<Arc<str>>,
        message_id: impl Into<Arc<str>>,
    ) -> Self {
        Self {
            damage_type,
            custom: Some(Arc::new(CustomDamageTypeIdentity {
                resource_id: resource_id.into(),
                message_id: message_id.into(),
            })),
        }
    }

    #[must_use]
    pub fn message_id(&self) -> &str {
        self.custom
            .as_ref()
            .map_or(self.damage_type.message_id, |custom| {
                custom.message_id.as_ref()
            })
    }

    #[must_use]
    pub fn resource_id(&self) -> Option<&str> {
        self.custom
            .as_ref()
            .map(|custom| custom.resource_id.as_ref())
    }

    #[must_use]
    pub const fn custom_identity(&self) -> Option<&Arc<CustomDamageTypeIdentity>> {
        self.custom.as_ref()
    }
}
