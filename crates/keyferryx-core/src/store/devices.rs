//! Device registry and opaque metadata rows.
use rusqlite::{params, Connection, OptionalExtension};

use crate::{
    identity::DeviceId,
    store::{
        types::{Device, UnixSeconds},
        Store, StoreError,
    },
};

impl Store<'_> {
    /// Inserts a device enrollment record.
    ///
    /// # Errors
    /// Returns SQLite errors, including a duplicate `device_id`.
    pub fn add_device(&mut self, device: &Device) -> Result<(), StoreError> {
        self.connection.execute(
            "INSERT INTO devices \
             (device_id, x25519_recipient, ed25519_pub, name, added_at, revoked_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                device.device_id.to_string(),
                device.x25519_recipient.to_string(),
                device.ed25519_pub.as_slice(),
                device.name,
                device.added_at.value(),
                device.revoked_at.map(UnixSeconds::value),
            ],
        )?;
        Ok(())
    }

    /// Replaces a device record; the identifier itself cannot change.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the device is not enrolled.
    pub fn update_device(&mut self, device: &Device) -> Result<(), StoreError> {
        let changed = self.connection.execute(
            "UPDATE devices SET x25519_recipient = ?2, ed25519_pub = ?3, name = ?4, \
             added_at = ?5, revoked_at = ?6 WHERE device_id = ?1",
            params![
                device.device_id.to_string(),
                device.x25519_recipient.to_string(),
                device.ed25519_pub.as_slice(),
                device.name,
                device.added_at.value(),
                device.revoked_at.map(UnixSeconds::value),
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// Reads one device record.
    ///
    /// # Errors
    /// Returns [`StoreError::Integrity`] for unparsable stored keys.
    pub fn get_device(&self, id: DeviceId) -> Result<Option<Device>, StoreError> {
        read_device(&self.connection, id)
    }

    /// Lists every enrolled device ordered by enrollment time.
    ///
    /// # Errors
    /// Returns [`StoreError::Integrity`] for unparsable stored keys.
    pub fn list_devices(&self) -> Result<Vec<Device>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT device_id, x25519_recipient, ed25519_pub, name, added_at, revoked_at \
             FROM devices ORDER BY added_at, device_id",
        )?;
        let rows = statement.query_map([], DeviceRow::from_row)?;
        let mut devices = Vec::new();
        for row in rows {
            devices.push(row?.into_device()?);
        }
        Ok(devices)
    }

    /// Deletes a device record.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the device is not enrolled.
    pub fn remove_device(&mut self, id: DeviceId) -> Result<(), StoreError> {
        let changed = self
            .connection
            .execute("DELETE FROM devices WHERE device_id = ?1", [id.to_string()])?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// Stores an opaque metadata value, replacing any previous one.
    ///
    /// # Errors
    /// Returns SQLite errors.
    pub fn set_meta(&mut self, key: &str, value: &[u8]) -> Result<(), StoreError> {
        write_meta(&self.connection, key, value)
    }

    /// Reads an opaque metadata value.
    ///
    /// # Errors
    /// Returns SQLite errors.
    pub fn get_meta(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self
            .connection
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }
}

/// Upserts one metadata row, so a caller already inside a transaction writes the
/// same statement as [`Store::set_meta`] without opening a second connection.
pub(super) fn write_meta(
    connection: &Connection,
    key: &str,
    value: &[u8],
) -> Result<(), StoreError> {
    connection.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Reads one metadata row through any connection, including an open transaction.
pub(super) fn read_meta(connection: &Connection, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
    Ok(connection
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()?)
}

/// Deletes one metadata row through any connection, including an open transaction.
pub(super) fn delete_meta(connection: &Connection, key: &str) -> Result<(), StoreError> {
    connection.execute("DELETE FROM meta WHERE key = ?1", [key])?;
    Ok(())
}

/// Reads one device row through any connection, including an open transaction, so
/// a caller can decide on the same snapshot it is about to write.
pub(super) fn read_device(
    connection: &Connection,
    id: DeviceId,
) -> Result<Option<Device>, StoreError> {
    let row = connection
        .query_row(
            "SELECT device_id, x25519_recipient, ed25519_pub, name, added_at, revoked_at \
             FROM devices WHERE device_id = ?1",
            [id.to_string()],
            DeviceRow::from_row,
        )
        .optional()?;
    row.map(DeviceRow::into_device).transpose()
}

/// Raw device row; parsing happens in [`DeviceRow::into_device`].
struct DeviceRow {
    device_id: String,
    recipient: String,
    public: Vec<u8>,
    name: String,
    added_at: i64,
    revoked_at: Option<i64>,
}
impl DeviceRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            device_id: row.get(0)?,
            recipient: row.get(1)?,
            public: row.get(2)?,
            name: row.get(3)?,
            added_at: row.get(4)?,
            revoked_at: row.get(5)?,
        })
    }

    fn into_device(self) -> Result<Device, StoreError> {
        Ok(Device {
            device_id: self.device_id.parse().map_err(|_| StoreError::Integrity)?,
            x25519_recipient: self.recipient.parse().map_err(|_| StoreError::Integrity)?,
            ed25519_pub: <[u8; 32]>::try_from(self.public.as_slice())
                .map_err(|_| StoreError::Integrity)?,
            name: self.name,
            added_at: UnixSeconds::new(self.added_at),
            revoked_at: self.revoked_at.map(UnixSeconds::new),
        })
    }
}
