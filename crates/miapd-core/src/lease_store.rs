//! Persistence for DUID, current lease, and in-flight migrations (§11).
//! Kept behind a trait so the domain and DHCP layers can be tested without
//! touching disk.

use crate::error::StoreError;
use crate::lease::{AppliedDownstream, InFlightMigration, Lease, LeaseTimer};
use crate::types::{
    DelegatedPrefix, DownstreamInterface, DownstreamPrefix, Duid, Iaid, InterfaceName,
    LifetimeSeconds, PreferredLifetime, ValidLifetime,
};
use rusqlite::Connection;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub trait LeaseStore: Send + Sync {
    fn load_duid(&self) -> Result<Option<Duid>, StoreError>;
    fn save_duid(&self, duid: &Duid) -> Result<(), StoreError>;

    fn load_lease(&self) -> Result<Option<Lease>, StoreError>;
    fn save_lease(&self, lease: &Lease) -> Result<(), StoreError>;
    fn clear_lease(&self) -> Result<(), StoreError>;

    fn load_migrations(&self) -> Result<Vec<InFlightMigration>, StoreError>;
    fn save_migration(&self, migration: &InFlightMigration) -> Result<(), StoreError>;
    fn clear_migration(
        &self,
        interface: &DownstreamInterface,
        old_prefix: &DownstreamPrefix,
    ) -> Result<(), StoreError>;

    /// The applied-downstream ledger (see [`AppliedDownstream`]): one
    /// entry per interface, upserted before each install and cleared on
    /// withdrawal, so startup reconciliation can find and clean config
    /// orphaned on interfaces that left the downstream set.
    fn load_applied(&self) -> Result<Vec<AppliedDownstream>, StoreError>;
    /// Upsert by interface — an interface has exactly one current entry.
    fn record_applied(&self, applied: &AppliedDownstream) -> Result<(), StoreError>;
    /// Clear the entry for `interface` only if it still records `prefix`
    /// — a §9 migration's drain must not clear the ledger entry that
    /// meanwhile points at the interface's *new* prefix.
    fn clear_applied(
        &self,
        interface: &DownstreamInterface,
        prefix: &DownstreamPrefix,
    ) -> Result<(), StoreError>;
}

/// `rusqlite`-backed store. Works equally against a file path or `:memory:`
/// (used by tests, per the design brief's testing strategy §16).
pub struct SqliteLeaseStore {
    conn: Mutex<Connection>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS lease (
    id                 INTEGER PRIMARY KEY CHECK (id = 0),
    server_duid        BLOB NOT NULL,
    iaid               INTEGER NOT NULL,
    delegated_prefix   TEXT NOT NULL,
    t1                 INTEGER NOT NULL,
    t2                 INTEGER NOT NULL,
    preferred_lifetime INTEGER NOT NULL,
    valid_lifetime     INTEGER NOT NULL,
    acquired_at        INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS migration (
    interface           TEXT NOT NULL,
    old_prefix          TEXT NOT NULL,
    switch_address      TEXT,
    deprecate_deadline  INTEGER NOT NULL,
    PRIMARY KEY (interface, old_prefix)
);
CREATE TABLE IF NOT EXISTS applied (
    interface       TEXT PRIMARY KEY,
    prefix          TEXT NOT NULL,
    switch_address  TEXT NOT NULL
);
";

impl SqliteLeaseStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let conn = Connection::open(path)?;
        Self::from_connection(conn)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self, StoreError> {
        conn.execute_batch(SCHEMA)?;
        // Upgrade databases created before `switch_address` existed;
        // "duplicate column name" on an already-current schema is fine.
        let _ = conn.execute("ALTER TABLE migration ADD COLUMN switch_address TEXT", []);
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn to_unix(t: SystemTime) -> i64 {
        t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64
    }

    fn from_unix(secs: i64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs.max(0) as u64)
    }
}

impl LeaseStore for SqliteLeaseStore {
    fn load_duid(&self) -> Result<Option<Duid>, StoreError> {
        let conn = self.conn.lock().expect("lease store mutex poisoned");
        conn.query_row(
            "SELECT value FROM meta WHERE key = 'client_duid'",
            [],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .map(|bytes| Some(Duid::new(bytes)))
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e.into()),
        })
    }

    fn save_duid(&self, duid: &Duid) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("lease store mutex poisoned");
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('client_duid', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            (duid.as_bytes(),),
        )?;
        Ok(())
    }

    fn load_lease(&self) -> Result<Option<Lease>, StoreError> {
        let conn = self.conn.lock().expect("lease store mutex poisoned");
        conn.query_row(
            "SELECT server_duid, iaid, delegated_prefix, t1, t2, \
             preferred_lifetime, valid_lifetime, acquired_at \
             FROM lease WHERE id = 0",
            [],
            |row| {
                let server_duid: Vec<u8> = row.get(0)?;
                let iaid: u32 = row.get(1)?;
                let delegated_prefix: String = row.get(2)?;
                let t1: u32 = row.get(3)?;
                let t2: u32 = row.get(4)?;
                let preferred_lifetime: u32 = row.get(5)?;
                let valid_lifetime: u32 = row.get(6)?;
                let acquired_at: i64 = row.get(7)?;
                Ok((
                    server_duid,
                    iaid,
                    delegated_prefix,
                    t1,
                    t2,
                    preferred_lifetime,
                    valid_lifetime,
                    acquired_at,
                ))
            },
        )
        .map(
            |(server_duid, iaid, delegated_prefix, t1, t2, preferred, valid, acquired_at)| {
                let net = delegated_prefix
                    .parse()
                    .map_err(|_| StoreError::Corrupt(format!("bad prefix {delegated_prefix:?}")))?;
                Ok(Some(Lease {
                    server_duid: Duid::new(server_duid),
                    iaid: Iaid::new(iaid),
                    delegated_prefix: DelegatedPrefix::new(net),
                    t1: LeaseTimer::from_raw(t1),
                    t2: LeaseTimer::from_raw(t2),
                    preferred_lifetime: PreferredLifetime(LifetimeSeconds::from_raw(preferred)),
                    valid_lifetime: ValidLifetime(LifetimeSeconds::from_raw(valid)),
                    acquired_at: Self::from_unix(acquired_at),
                }))
            },
        )
        .unwrap_or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e.into()),
        })
    }

    fn save_lease(&self, lease: &Lease) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("lease store mutex poisoned");
        conn.execute(
            "INSERT INTO lease (id, server_duid, iaid, delegated_prefix, t1, t2, \
             preferred_lifetime, valid_lifetime, acquired_at) \
             VALUES (0, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT(id) DO UPDATE SET \
                server_duid = excluded.server_duid, \
                iaid = excluded.iaid, \
                delegated_prefix = excluded.delegated_prefix, \
                t1 = excluded.t1, \
                t2 = excluded.t2, \
                preferred_lifetime = excluded.preferred_lifetime, \
                valid_lifetime = excluded.valid_lifetime, \
                acquired_at = excluded.acquired_at",
            (
                lease.server_duid.as_bytes(),
                lease.iaid.get(),
                lease.delegated_prefix.net().to_string(),
                lease.t1.as_raw(),
                lease.t2.as_raw(),
                lease.preferred_lifetime.0.as_raw(),
                lease.valid_lifetime.0.as_raw(),
                Self::to_unix(lease.acquired_at),
            ),
        )?;
        Ok(())
    }

    fn clear_lease(&self) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("lease store mutex poisoned");
        conn.execute("DELETE FROM lease WHERE id = 0", [])?;
        Ok(())
    }

    fn load_migrations(&self) -> Result<Vec<InFlightMigration>, StoreError> {
        let conn = self.conn.lock().expect("lease store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT interface, old_prefix, switch_address, deprecate_deadline FROM migration",
        )?;
        let rows = stmt.query_map([], |row| {
            let interface: String = row.get(0)?;
            let old_prefix: String = row.get(1)?;
            let switch_address: Option<String> = row.get(2)?;
            let deadline: i64 = row.get(3)?;
            Ok((interface, old_prefix, switch_address, deadline))
        })?;

        rows.map(|r| {
            let (interface, old_prefix, switch_address, deadline) = r?;
            let interface = InterfaceName::new(interface.clone())
                .map(DownstreamInterface::new)
                .map_err(|_| StoreError::Corrupt(format!("bad interface {interface:?}")))?;
            let net = old_prefix
                .parse()
                .map_err(|_| StoreError::Corrupt(format!("bad prefix {old_prefix:?}")))?;
            let old_prefix = DownstreamPrefix::new(net)
                .map_err(|_| StoreError::Corrupt(format!("prefix {old_prefix:?} is not a /64")))?;
            let switch_address = switch_address
                .map(|raw| {
                    raw.parse()
                        .map_err(|_| StoreError::Corrupt(format!("bad switch address {raw:?}")))
                })
                .transpose()?;
            Ok(InFlightMigration {
                interface,
                old_prefix,
                switch_address,
                deprecate_deadline: Self::from_unix(deadline),
            })
        })
        .collect()
    }

    fn save_migration(&self, migration: &InFlightMigration) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("lease store mutex poisoned");
        conn.execute(
            "INSERT INTO migration (interface, old_prefix, switch_address, deprecate_deadline) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(interface, old_prefix) DO UPDATE SET \
                switch_address = excluded.switch_address, \
                deprecate_deadline = excluded.deprecate_deadline",
            (
                migration.interface.name().as_str(),
                migration.old_prefix.net().to_string(),
                migration.switch_address.map(|a| a.to_string()),
                Self::to_unix(migration.deprecate_deadline),
            ),
        )?;
        Ok(())
    }

    fn clear_migration(
        &self,
        interface: &DownstreamInterface,
        old_prefix: &DownstreamPrefix,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("lease store mutex poisoned");
        conn.execute(
            "DELETE FROM migration WHERE interface = ?1 AND old_prefix = ?2",
            (interface.name().as_str(), old_prefix.net().to_string()),
        )?;
        Ok(())
    }

    fn load_applied(&self) -> Result<Vec<AppliedDownstream>, StoreError> {
        let conn = self.conn.lock().expect("lease store mutex poisoned");
        let mut stmt = conn.prepare("SELECT interface, prefix, switch_address FROM applied")?;
        let rows = stmt.query_map([], |row| {
            let interface: String = row.get(0)?;
            let prefix: String = row.get(1)?;
            let switch_address: String = row.get(2)?;
            Ok((interface, prefix, switch_address))
        })?;

        rows.map(|r| {
            let (interface, prefix, switch_address) = r?;
            let interface = InterfaceName::new(interface.clone())
                .map(DownstreamInterface::new)
                .map_err(|_| StoreError::Corrupt(format!("bad interface {interface:?}")))?;
            let net = prefix
                .parse()
                .map_err(|_| StoreError::Corrupt(format!("bad prefix {prefix:?}")))?;
            let prefix = DownstreamPrefix::new(net)
                .map_err(|_| StoreError::Corrupt(format!("prefix {prefix:?} is not a /64")))?;
            let switch_address = switch_address.parse().map_err(|_| {
                StoreError::Corrupt(format!("bad switch address {switch_address:?}"))
            })?;
            Ok(AppliedDownstream {
                interface,
                prefix,
                switch_address,
            })
        })
        .collect()
    }

    fn record_applied(&self, applied: &AppliedDownstream) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("lease store mutex poisoned");
        conn.execute(
            "INSERT INTO applied (interface, prefix, switch_address) \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT(interface) DO UPDATE SET \
                prefix = excluded.prefix, \
                switch_address = excluded.switch_address",
            (
                applied.interface.name().as_str(),
                applied.prefix.net().to_string(),
                applied.switch_address.to_string(),
            ),
        )?;
        Ok(())
    }

    fn clear_applied(
        &self,
        interface: &DownstreamInterface,
        prefix: &DownstreamPrefix,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("lease store mutex poisoned");
        conn.execute(
            "DELETE FROM applied WHERE interface = ?1 AND prefix = ?2",
            (interface.name().as_str(), prefix.net().to_string()),
        )?;
        Ok(())
    }
}

/// In-memory mock for tests that don't want the sqlite dependency in the
/// loop at all (e.g. `Dhcp6Client` unit tests).
#[derive(Default)]
pub struct MockLeaseStore {
    duid: Mutex<Option<Duid>>,
    lease: Mutex<Option<Lease>>,
    migrations: Mutex<Vec<InFlightMigration>>,
    applied: Mutex<Vec<AppliedDownstream>>,
}

impl LeaseStore for MockLeaseStore {
    fn load_duid(&self) -> Result<Option<Duid>, StoreError> {
        Ok(self.duid.lock().expect("mock store mutex poisoned").clone())
    }

    fn save_duid(&self, duid: &Duid) -> Result<(), StoreError> {
        *self.duid.lock().expect("mock store mutex poisoned") = Some(duid.clone());
        Ok(())
    }

    fn load_lease(&self) -> Result<Option<Lease>, StoreError> {
        Ok(self
            .lease
            .lock()
            .expect("mock store mutex poisoned")
            .clone())
    }

    fn save_lease(&self, lease: &Lease) -> Result<(), StoreError> {
        *self.lease.lock().expect("mock store mutex poisoned") = Some(lease.clone());
        Ok(())
    }

    fn clear_lease(&self) -> Result<(), StoreError> {
        *self.lease.lock().expect("mock store mutex poisoned") = None;
        Ok(())
    }

    fn load_migrations(&self) -> Result<Vec<InFlightMigration>, StoreError> {
        Ok(self
            .migrations
            .lock()
            .expect("mock store mutex poisoned")
            .clone())
    }

    fn save_migration(&self, migration: &InFlightMigration) -> Result<(), StoreError> {
        let mut migrations = self.migrations.lock().expect("mock store mutex poisoned");
        migrations.retain(|m| {
            !(m.interface == migration.interface && m.old_prefix == migration.old_prefix)
        });
        migrations.push(migration.clone());
        Ok(())
    }

    fn clear_migration(
        &self,
        interface: &DownstreamInterface,
        old_prefix: &DownstreamPrefix,
    ) -> Result<(), StoreError> {
        let mut migrations = self.migrations.lock().expect("mock store mutex poisoned");
        migrations.retain(|m| !(&m.interface == interface && &m.old_prefix == old_prefix));
        Ok(())
    }

    fn load_applied(&self) -> Result<Vec<AppliedDownstream>, StoreError> {
        Ok(self
            .applied
            .lock()
            .expect("mock store mutex poisoned")
            .clone())
    }

    fn record_applied(&self, applied: &AppliedDownstream) -> Result<(), StoreError> {
        let mut entries = self.applied.lock().expect("mock store mutex poisoned");
        entries.retain(|a| a.interface != applied.interface);
        entries.push(applied.clone());
        Ok(())
    }

    fn clear_applied(
        &self,
        interface: &DownstreamInterface,
        prefix: &DownstreamPrefix,
    ) -> Result<(), StoreError> {
        let mut entries = self.applied.lock().expect("mock store mutex poisoned");
        entries.retain(|a| !(&a.interface == interface && &a.prefix == prefix));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PrefixOffset;

    fn sample_lease() -> Lease {
        Lease {
            server_duid: Duid::new(vec![0, 1, 2, 3]),
            iaid: Iaid::new(7),
            delegated_prefix: DelegatedPrefix::new("2001:db8:abcd::/56".parse().unwrap()),
            t1: LeaseTimer::Seconds(1800),
            t2: LeaseTimer::Seconds(2880),
            preferred_lifetime: PreferredLifetime(LifetimeSeconds::Finite(3600)),
            valid_lifetime: ValidLifetime(LifetimeSeconds::Finite(7200)),
            acquired_at: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        }
    }

    #[test]
    fn duid_round_trips() {
        let store = SqliteLeaseStore::open_in_memory().unwrap();
        assert_eq!(store.load_duid().unwrap(), None);
        let duid = Duid::new(vec![9, 8, 7]);
        store.save_duid(&duid).unwrap();
        assert_eq!(store.load_duid().unwrap(), Some(duid));
    }

    #[test]
    fn lease_round_trips_and_clears() {
        let store = SqliteLeaseStore::open_in_memory().unwrap();
        assert_eq!(store.load_lease().unwrap(), None);
        let lease = sample_lease();
        store.save_lease(&lease).unwrap();
        assert_eq!(store.load_lease().unwrap(), Some(lease.clone()));

        // Saving again (renewal) overwrites rather than erroring.
        let mut renewed = lease.clone();
        renewed.valid_lifetime = ValidLifetime(LifetimeSeconds::Finite(9999));
        store.save_lease(&renewed).unwrap();
        assert_eq!(store.load_lease().unwrap(), Some(renewed));

        store.clear_lease().unwrap();
        assert_eq!(store.load_lease().unwrap(), None);
    }

    #[test]
    fn migrations_round_trip_and_resume_after_restart() {
        let store = SqliteLeaseStore::open_in_memory().unwrap();
        let interface = DownstreamInterface::new(InterfaceName::new("Ethernet1").unwrap());
        let old_prefix = DelegatedPrefix::new("2001:db8:abcd::/56".parse().unwrap())
            .downstream_prefix(PrefixOffset::new(0))
            .unwrap();

        let migration = InFlightMigration {
            interface: interface.clone(),
            old_prefix,
            switch_address: Some("2001:db8:abcd::1".parse().unwrap()),
            deprecate_deadline: UNIX_EPOCH + Duration::from_secs(1_700_001_000),
        };
        store.save_migration(&migration).unwrap();

        // Simulate a restart: a fresh handle over the same data would see
        // this, and here we just reload from the same connection.
        let loaded = store.load_migrations().unwrap();
        assert_eq!(loaded, vec![migration]);

        store.clear_migration(&interface, &old_prefix).unwrap();
        assert!(store.load_migrations().unwrap().is_empty());
    }

    #[test]
    fn applied_ledger_round_trips_upserts_and_clears() {
        let store = SqliteLeaseStore::open_in_memory().unwrap();
        let interface = DownstreamInterface::new(InterfaceName::new("Ethernet1").unwrap());
        let prefix = DelegatedPrefix::new("2001:db8:abcd::/56".parse().unwrap())
            .downstream_prefix(PrefixOffset::new(0))
            .unwrap();
        let new_prefix = DelegatedPrefix::new("2001:db8:abcd::/56".parse().unwrap())
            .downstream_prefix(PrefixOffset::new(1))
            .unwrap();

        let entry = AppliedDownstream {
            interface: interface.clone(),
            prefix,
            switch_address: "2001:db8:abcd::1".parse().unwrap(),
        };
        store.record_applied(&entry).unwrap();
        assert_eq!(store.load_applied().unwrap(), vec![entry.clone()]);

        // Upsert by interface: a re-plan to a new prefix replaces the row.
        let updated = AppliedDownstream {
            prefix: new_prefix,
            ..entry
        };
        store.record_applied(&updated).unwrap();
        assert_eq!(store.load_applied().unwrap(), vec![updated.clone()]);

        // Clearing with the *old* prefix must not touch the updated row
        // (the §9 drain-vs-ledger guarantee)...
        store.clear_applied(&interface, &prefix).unwrap();
        assert_eq!(store.load_applied().unwrap(), vec![updated]);
        // ...while the matching prefix clears it.
        store.clear_applied(&interface, &new_prefix).unwrap();
        assert!(store.load_applied().unwrap().is_empty());
    }

    #[test]
    fn mock_store_matches_trait_semantics() {
        let store = MockLeaseStore::default();
        assert_eq!(store.load_lease().unwrap(), None);
        let lease = sample_lease();
        store.save_lease(&lease).unwrap();
        assert_eq!(store.load_lease().unwrap(), Some(lease));
        store.clear_lease().unwrap();
        assert_eq!(store.load_lease().unwrap(), None);
    }
}
