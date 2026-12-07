use std::borrow::Cow;

use crate::{
    ClientPacket, ServerPacket, VarInt,
    ser::{NetworkReadExt, NetworkWriteExt, ReadingError, WritingError},
};
use pumpkin_data::packet::clientbound::play::RECIPE_BOOK_REMOVE;
use pumpkin_macros::java_packet;
use pumpkin_util::version::JavaMinecraftVersion;
const MAX_RECIPE_COUNT: usize = crate::MAX_PACKET_DATA_SIZE;

#[java_packet(RECIPE_BOOK_REMOVE)]
#[doc(hidden)]
pub struct CRecipeBookRemoveImpl<R> {
    pub recipes: R,
}

pub type CRecipeBookRemove<'a> = CRecipeBookRemoveImpl<&'a [VarInt]>;
pub type CRecipeBookRemoveOwned<'a> = CRecipeBookRemoveImpl<Cow<'a, [VarInt]>>;

impl<'a> CRecipeBookRemoveImpl<&'a [VarInt]> {
    #[must_use]
    pub const fn new(recipes: &'a [VarInt]) -> Self {
        Self { recipes }
    }
}

impl<R: AsRef<[VarInt]>> ClientPacket for CRecipeBookRemoveImpl<R> {
    fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let recipes = self.recipes.as_ref();
        write.write_var_int(&VarInt(recipes.len() as i32))?;
        for recipe in recipes {
            write.write_var_int(recipe)?;
        }
        Ok(())
    }
}

impl<'a> ServerPacket<'a> for CRecipeBookRemoveImpl<Cow<'a, [VarInt]>> {
    fn read(bytebuf: &mut &'a [u8], _version: &JavaMinecraftVersion) -> Result<Self, ReadingError> {
        let count = usize::try_from(bytebuf.get_var_int()?.0)
            .ok()
            .filter(|count| *count <= bytebuf.len() && *count <= MAX_RECIPE_COUNT)
            .ok_or_else(|| {
                ReadingError::TooLarge("recipe book removal count exceeds remaining packet".into())
            })?;
        let mut recipes = Vec::with_capacity(count);
        for _ in 0..count {
            recipes.push(bytebuf.get_var_int()?);
        }
        Ok(Self {
            recipes: Cow::Owned(recipes),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::CRecipeBookRemoveOwned;
    use crate::{ServerPacket, VarInt, ser::ReadingError};
    use pumpkin_util::version::JavaMinecraftVersion;

    #[test]
    fn read_packet_owns_decoded_recipe_ids() -> Result<(), ReadingError> {
        let bytes = [1, 0xac, 0x02];
        let mut payload = bytes.as_slice();
        let packet = CRecipeBookRemoveOwned::read(&mut payload, &JavaMinecraftVersion::V_26_3)?;

        assert!(matches!(&packet.recipes, Cow::Owned(_)));
        assert_eq!(packet.recipes.as_ref(), &[VarInt(300)]);
        assert!(payload.is_empty());
        Ok(())
    }

    #[test]
    fn rejects_negative_recipe_count() {
        let bytes = [0xff, 0xff, 0xff, 0xff, 0x0f];
        let result =
            CRecipeBookRemoveOwned::read(&mut bytes.as_slice(), &JavaMinecraftVersion::V_26_3);

        assert!(matches!(result, Err(ReadingError::TooLarge(_))));
    }

    #[test]
    fn rejects_recipe_count_larger_than_remaining_packet_bytes() {
        let bytes = [2, 0];
        let result =
            CRecipeBookRemoveOwned::read(&mut bytes.as_slice(), &JavaMinecraftVersion::V_26_3);

        assert!(matches!(result, Err(ReadingError::TooLarge(_))));
    }
}
