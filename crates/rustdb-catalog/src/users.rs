//! Users and what they may do (docs/phase10/SECURITY_DESIGN.md): the catalog records of
//! file format 5, and the calls that change them. Whether a statement is allowed is
//! decided in `rustdb-execution`.
//!
//! **Records.** All integers little-endian. Each starts with the marker `u32::MAX - 1`,
//! which is never a table id:
//!
//! | kind u8   | then                                                              |
//! |-----------|-------------------------------------------------------------------|
//! | 1, user   | user id u32 (same counter as table ids), flags u8 (bit 0: administrator), name (u16 length + bytes), password hash (u16 length + bytes) |
//! | 2, right  | user id u32, table id u32, rights u8 (bit 0 SELECT, 1 INSERT, 2 UPDATE, 3 DELETE; never 0) |

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use rustdb_common::{Error, Result};
use rustdb_storage::BufferPool;

use crate::catalog::{put_name, Catalog, Reader};
use crate::database::Database;
use crate::heap::{Chain, RowId};
use crate::types::{normalize_name, TableId};

pub(crate) const SECURITY_MARKER: u32 = u32::MAX - 1;
const KIND_USER: u8 = 1;
const KIND_RIGHT: u8 = 2;
const FLAG_ADMIN: u8 = 1;
const MAX_HASH: usize = 512;

/// What a user may do with a table: any of SELECT, INSERT, UPDATE and DELETE.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct Rights(u8);

impl Rights {
    pub const NONE: Rights = Rights(0);
    pub const SELECT: Rights = Rights(1);
    pub const INSERT: Rights = Rights(2);
    pub const UPDATE: Rights = Rights(4);
    pub const DELETE: Rights = Rights(8);
    pub const ALL: Rights = Rights(15);

    /// Whether every right in `other` is in these.
    pub fn include(self, other: Rights) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn is_none(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub fn and(self, other: Rights) -> Rights {
        Rights(self.0 | other.0)
    }

    #[must_use]
    pub fn without(self, other: Rights) -> Rights {
        Rights(self.0 & !other.0)
    }
}

impl fmt::Display for Rights {
    /// `SELECT, INSERT`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = [
            (Rights::SELECT, "SELECT"),
            (Rights::INSERT, "INSERT"),
            (Rights::UPDATE, "UPDATE"),
            (Rights::DELETE, "DELETE"),
        ];
        let names: Vec<&str> = names
            .iter()
            .filter(|(right, _)| self.include(*right))
            .map(|(_, name)| *name)
            .collect();
        f.write_str(&names.join(", "))
    }
}

impl fmt::Debug for Rights {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{self}]")
    }
}

/// A user of the database.
#[derive(Clone, PartialEq, Eq)]
pub struct User {
    pub id: u32,
    pub name: String,
    /// Administrators may do everything.
    pub admin: bool,
    /// The password's hash, as text that names the method (`$argon2id$...`).
    pub password_hash: String,
    catalog_rid: RowId,
}

impl fmt::Debug for User {
    /// Without the hash.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("User")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("admin", &self.admin)
            .finish_non_exhaustive()
    }
}

/// The users and rights of a database, kept in memory with the catalog. Shared: whoever
/// logs in looks at the last committed copy without waiting for a turn.
#[derive(Debug, Default, Clone)]
pub struct Users {
    by_name: BTreeMap<String, User>,
    /// By user and table.
    rights: BTreeMap<(u32, TableId), (Rights, RowId)>,
}

impl Users {
    /// Takes in a record read from the file. Returns the id a user record uses.
    pub(crate) fn load(&mut self, bytes: &[u8], rid: RowId) -> Result<Option<u32>> {
        let bad = |why: &str| Error::Corrupt(format!("catalog record {rid} (security): {why}"));
        match decode(bytes, rid).ok_or_else(|| bad("malformed"))? {
            Record::User(user) => {
                if normalize_name(&user.name, "user").ok().as_deref() != Some(&user.name) {
                    return Err(bad("the user's name is not in normalized form"));
                }
                let id = user.id;
                if self.by_name.insert(user.name.clone(), user).is_some() {
                    return Err(bad("two users have the same name"));
                }
                Ok(Some(id))
            }
            Record::Right(key, rights) => {
                if self.rights.insert(key, (rights, rid)).is_some() {
                    return Err(bad("rights are given twice"));
                }
                Ok(None)
            }
        }
    }

    /// Checks the rights against the users and tables, once all records are read.
    pub(crate) fn check(&self, table_exists: impl Fn(TableId) -> bool) -> Result<()> {
        for (user, table) in self.rights.keys() {
            if !self.by_name.values().any(|u| u.id == *user) || !table_exists(*table) {
                return Err(Error::Corrupt(format!(
                    "rights of user {user} on table {table}, but one of them does not exist"
                )));
            }
        }
        if !self.by_name.is_empty() && !self.by_name.values().any(|u| u.admin) {
            return Err(Error::Corrupt(
                "the database has users, but no administrator".into(),
            ));
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    /// A user by name (case-insensitive).
    pub fn get(&self, name: &str) -> Result<&User> {
        self.by_name
            .get(&name.to_ascii_lowercase())
            .ok_or_else(|| Error::InvalidInput(format!("no user named {name}")))
    }

    /// Deletes the rights whose user and table `matches`.
    pub(crate) fn remove_rights(
        &mut self,
        pool: &mut BufferPool,
        matches: impl Fn(u32, TableId) -> bool,
    ) -> Result<()> {
        let keys: Vec<_> = self
            .rights
            .keys()
            .filter(|(user, table)| matches(*user, *table))
            .copied()
            .collect();
        for key in keys {
            let (_, rid) = self.rights.remove(&key).expect("just listed");
            delete(pool, rid)?;
        }
        Ok(())
    }
}

fn delete(pool: &mut BufferPool, rid: RowId) -> Result<()> {
    if Chain::CATALOG.delete(pool, rid)? {
        Ok(())
    } else {
        Err(Error::Corrupt(format!("security record {rid} is missing")))
    }
}

enum Record {
    User(User),
    Right((u32, TableId), Rights),
}

fn encode_user(user: &User) -> Vec<u8> {
    let mut out = SECURITY_MARKER.to_le_bytes().to_vec();
    out.push(KIND_USER);
    out.extend_from_slice(&user.id.to_le_bytes());
    out.push(if user.admin { FLAG_ADMIN } else { 0 });
    put_name(&mut out, &user.name);
    put_name(&mut out, &user.password_hash);
    out
}

fn encode_right(user: u32, table: TableId, rights: Rights) -> Vec<u8> {
    let mut out = SECURITY_MARKER.to_le_bytes().to_vec();
    out.push(KIND_RIGHT);
    out.extend_from_slice(&user.to_le_bytes());
    out.extend_from_slice(&table.to_le_bytes());
    out.push(rights.0);
    out
}

fn decode(bytes: &[u8], rid: RowId) -> Option<Record> {
    let mut r = Reader::new(bytes);
    if r.u32()? != SECURITY_MARKER {
        return None;
    }
    let record = match r.u8()? {
        KIND_USER => {
            let id = r.u32()?;
            let flags = r.u8()?;
            let name = r.name()?;
            let password_hash = r.name()?;
            if id == 0 || flags & !FLAG_ADMIN != 0 || password_hash.is_empty() {
                return None;
            }
            Record::User(User {
                id,
                name,
                admin: flags & FLAG_ADMIN != 0,
                password_hash,
                catalog_rid: rid,
            })
        }
        KIND_RIGHT => {
            let key = (r.u32()?, r.u32()?);
            let rights = r.u8()?;
            if rights == 0 || rights & !Rights::ALL.0 != 0 {
                return None;
            }
            Record::Right(key, Rights(rights))
        }
        _ => return None,
    };
    r.at_end().then_some(record)
}

fn check_hash(hash: &str) -> Result<()> {
    if hash.is_empty() || hash.len() > MAX_HASH {
        return Err(Error::InvalidInput("not a password hash".into()));
    }
    Ok(())
}

impl Catalog {
    pub(crate) fn users_mut(&mut self) -> &mut Users {
        Arc::make_mut(&mut self.users)
    }

    pub(crate) fn insert_record(&mut self, pool: &mut BufferPool, bytes: &[u8]) -> Result<RowId> {
        let last = self.last_page_or_new(pool)?;
        let (rid, last) = Chain::CATALOG.insert(pool, last, bytes)?;
        self.last_page = Some(last);
        Ok(rid)
    }

    fn update_record(&mut self, pool: &mut BufferPool, rid: RowId, bytes: &[u8]) -> Result<RowId> {
        let last = self.last_page_or_new(pool)?;
        let (rid, last) = Chain::CATALOG
            .update(pool, last, rid, bytes)?
            .ok_or_else(|| Error::Corrupt(format!("security record {rid} is missing")))?;
        self.last_page = Some(last);
        Ok(rid)
    }

    fn change_rights(
        &mut self,
        pool: &mut BufferPool,
        user: u32,
        table: TableId,
        rights: Rights,
    ) -> Result<()> {
        let old = self.users.rights.get(&(user, table)).copied();
        let rid = match old {
            Some((_, rid)) if rights.is_none() => {
                delete(pool, rid)?;
                self.users_mut().rights.remove(&(user, table));
                return Ok(());
            }
            None if rights.is_none() => return Ok(()),
            Some((_, rid)) => self.update_record(pool, rid, &encode_right(user, table, rights))?,
            None => self.insert_record(pool, &encode_right(user, table, rights))?,
        };
        self.users_mut().rights.insert((user, table), (rights, rid));
        Ok(())
    }
}

/// Users and their rights.
impl Database {
    /// All users, sorted by name. A database without users asks nobody for a password.
    pub fn users(&self) -> impl Iterator<Item = &User> {
        self.catalog.users.by_name.values()
    }

    /// All users and rights as they are now.
    pub fn users_shared(&self) -> &Arc<Users> {
        &self.catalog.users
    }

    /// A user by name (case-insensitive).
    pub fn user(&self, name: &str) -> Result<&User> {
        self.catalog.users.get(name)
    }

    /// What was granted to a user on a table. Says nothing about administrators.
    pub fn rights(&self, user: u32, table: TableId) -> Rights {
        let rights = self.catalog.users.rights.get(&(user, table));
        rights.map_or(Rights::NONE, |(rights, _)| *rights)
    }

    /// Creates a user. The first one must be an administrator.
    pub fn create_user(&mut self, name: &str, password_hash: &str, admin: bool) -> Result<()> {
        let name = normalize_name(name, "user")?;
        check_hash(password_hash)?;
        if self.catalog.users.by_name.contains_key(&name) {
            return Err(Error::InvalidInput(format!("user {name} already exists")));
        }
        if self.catalog.users.by_name.is_empty() && !admin {
            return Err(Error::InvalidInput(
                "the first user must be an administrator: CREATE USER ... ADMIN".into(),
            ));
        }
        self.atomic(|db| {
            let mut user = User {
                id: db.catalog.take_id()?,
                name: name.clone(),
                admin,
                password_hash: password_hash.into(),
                catalog_rid: RowId {
                    page: rustdb_storage::PageId(0),
                    slot: 0,
                    generation: 0,
                },
            };
            let bytes = encode_user(&user);
            user.catalog_rid = db.catalog.insert_record(&mut db.pool, &bytes)?;
            db.catalog.users_mut().by_name.insert(name, user);
            Ok(())
        })
    }

    /// Gives a user a new password.
    pub fn set_password(&mut self, name: &str, password_hash: &str) -> Result<()> {
        check_hash(password_hash)?;
        let mut user = self.user(name)?.clone();
        user.password_hash = password_hash.into();
        self.atomic(|db| {
            let bytes = encode_user(&user);
            let rid = user.catalog_rid;
            user.catalog_rid = db.catalog.update_record(&mut db.pool, rid, &bytes)?;
            db.catalog
                .users_mut()
                .by_name
                .insert(user.name.clone(), user);
            Ok(())
        })
    }

    /// Drops a user and their rights. The last administrator goes last.
    pub fn drop_user(&mut self, name: &str) -> Result<()> {
        let user = self.user(name)?.clone();
        if user.admin && self.users().filter(|u| u.admin).count() == 1 && self.users().count() > 1 {
            return Err(Error::InvalidInput(format!(
                "{} is the last administrator, and there are other users",
                user.name
            )));
        }
        self.atomic(|db| {
            let users = db.catalog.users_mut();
            users.remove_rights(&mut db.pool, |u, _| u == user.id)?;
            users.by_name.remove(&user.name);
            delete(&mut db.pool, user.catalog_rid)
        })
    }

    /// The id by which rights on a table or a view are kept.
    fn relation(&self, name: &str) -> Result<TableId> {
        match self.view(name) {
            Some(view) => Ok(view.id),
            None => Ok(self.table(name)?.id),
        }
    }

    fn grantable(&self, rights: Rights, name: &str) -> Result<TableId> {
        if self.view(name).is_some() && !Rights::SELECT.include(rights) {
            return Err(Error::InvalidInput(format!(
                "{name} is a view, which can only be read: only SELECT can be granted on it"
            )));
        }
        self.relation(name)
    }

    /// Adds to a user's rights on a table or a view.
    pub fn grant(&mut self, rights: Rights, table: &str, user: &str) -> Result<()> {
        let (table, user) = (self.grantable(rights, table)?, self.user(user)?.clone());
        if user.admin {
            return Err(Error::InvalidInput(format!(
                "{} is an administrator and may do everything already",
                user.name
            )));
        }
        let rights = self.rights(user.id, table).and(rights);
        self.atomic(|db| {
            db.catalog
                .change_rights(&mut db.pool, user.id, table, rights)
        })
    }

    /// Takes away rights on a table; those the user does not have are ignored.
    pub fn revoke(&mut self, rights: Rights, table: &str, user: &str) -> Result<()> {
        let (table, user) = (self.relation(table)?, self.user(user)?.clone());
        if user.admin {
            return Err(Error::InvalidInput(format!(
                "{} is an administrator, whose rights cannot be taken away one by one",
                user.name
            )));
        }
        let rights = self.rights(user.id, table).without(rights);
        self.atomic(|db| {
            db.catalog
                .change_rights(&mut db.pool, user.id, table, rights)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use crate::types::{Column, DataType};

    const HASH: &str = "$argon2id$a hash";

    fn table(db: &mut Database, name: &str) {
        db.create_table(name, vec![Column::new("n", DataType::Integer)])
            .unwrap();
    }

    fn state(db: &Database) -> Vec<(String, bool, String, Vec<Rights>)> {
        let mut tables = db.tables();
        tables.sort_by_key(|t| t.id);
        db.users()
            .map(|u| {
                let rights = tables.iter().map(|t| db.rights(u.id, t.id)).collect();
                (u.name.clone(), u.admin, u.password_hash.clone(), rights)
            })
            .collect()
    }

    #[test]
    fn users_and_rights_survive_a_reopen() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        let mut db = Database::create(&path).unwrap();
        let err = db.create_user("ann", HASH, false).unwrap_err().to_string();
        assert!(err.contains("first user must be an administrator"), "{err}");
        // Before any table: the user's record is the catalog's first.
        db.create_user("Root", HASH, true).unwrap();
        for bad in ["root", "", "a b", "1a", &"x".repeat(64)] {
            assert!(db.create_user(bad, HASH, false).is_err(), "{bad}");
        }
        assert!(db.create_user("x", "", false).is_err());
        db.create_user("ann", HASH, false).unwrap();
        db.create_user("bob", HASH, false).unwrap();
        table(&mut db, "t");
        table(&mut db, "u");
        let some = Rights::SELECT.and(Rights::DELETE);
        db.grant(some, "t", "ann").unwrap();
        db.grant(Rights::INSERT, "T", "ANN").unwrap();
        db.grant(Rights::ALL, "u", "ann").unwrap();
        db.grant(Rights::SELECT, "t", "bob").unwrap();
        db.revoke(Rights::DELETE.and(Rights::UPDATE), "t", "ann")
            .unwrap();
        db.revoke(Rights::ALL, "t", "bob").unwrap();
        db.revoke(Rights::ALL, "t", "bob").unwrap();
        assert!(db.grant(Rights::ALL, "t", "root").is_err());
        assert!(db.revoke(Rights::ALL, "t", "root").is_err());
        assert!(db.grant(Rights::ALL, "t", "cy").is_err());
        assert!(db.grant(Rights::ALL, "v", "ann").is_err());
        db.set_password("bob", &"longer ".repeat(60)).unwrap();
        let expected = vec![
            (
                "ann".to_string(),
                false,
                HASH.to_string(),
                vec![Rights::SELECT.and(Rights::INSERT), Rights::ALL],
            ),
            (
                "bob".into(),
                false,
                "longer ".repeat(60),
                vec![Rights::NONE; 2],
            ),
            ("root".into(), true, HASH.into(), vec![Rights::NONE; 2]),
        ];
        assert_eq!(state(&db), expected);
        db.close().unwrap();
        let mut db = Database::open(&path).unwrap();
        assert_eq!(state(&db), expected);
        db.check_tables().unwrap();

        // Ids are used again after a reopen, rights must not be.
        let ann = db.user("ann").unwrap().id;
        db.drop_table("u").unwrap();
        db.close().unwrap();
        let mut db = Database::open(&path).unwrap(); // Refuses rights on no table.
        db.drop_user("ann").unwrap();
        let err = db.drop_user("root").unwrap_err().to_string();
        assert!(err.contains("last administrator"), "{err}");
        db.close().unwrap();
        let mut db = Database::open(&path).unwrap();
        db.create_user("eve", HASH, false).unwrap();
        table(&mut db, "u");
        assert!(db.catalog.users.rights.is_empty());
        assert!(!db.users().any(|u| u.id == ann && u.name != "eve"));
        db.drop_user("eve").unwrap();
        db.drop_user("bob").unwrap();
        db.drop_user("root").unwrap();
        assert_eq!(db.users().count(), 0);
    }

    #[test]
    fn a_rolled_back_change_is_gone() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        let mut db = Database::create(&path).unwrap();
        db.create_user("root", HASH, true).unwrap();
        db.create_user("ann", HASH, false).unwrap();
        table(&mut db, "t");
        let before = state(&db);
        db.begin().unwrap();
        db.grant(Rights::ALL, "t", "ann").unwrap();
        db.create_user("bob", HASH, true).unwrap();
        db.set_password("ann", "other").unwrap();
        // Others see the last commit.
        assert_eq!(db.read_committed(|db| state(db)), before);
        db.rollback();
        assert_eq!(state(&db), before);
        db.close().unwrap();
        assert_eq!(state(&Database::open(&path).unwrap()), before);
    }

    #[test]
    fn damaged_records_are_refused() {
        let rid = RowId {
            page: rustdb_storage::PageId(1),
            slot: 0,
            generation: 1,
        };
        let user = |name: &str, admin| {
            encode_user(&User {
                id: 7,
                name: name.into(),
                admin,
                password_hash: HASH.into(),
                catalog_rid: rid,
            })
        };
        let good = user("ann", true);
        assert_eq!(Users::default().load(&good, rid).unwrap(), Some(7));
        let right = encode_right(7, 3, Rights::SELECT);
        for length in 0..good.len() {
            assert!(Users::default().load(&good[..length], rid).is_err());
        }
        for length in 0..right.len() {
            assert!(Users::default().load(&right[..length], rid).is_err());
        }
        let change = |bytes: &[u8], at: usize, to: u8| {
            let mut bytes = bytes.to_vec();
            bytes[at] = to;
            Users::default().load(&bytes, rid).is_err()
        };
        assert!(change(&good, 4, 3), "unknown kind");
        assert!(change(&good, 5, 0), "id 0");
        assert!(change(&good, 9, 2), "unknown flag");
        assert!(change(&right, 13, 0), "no rights");
        assert!(change(&right, 13, 16), "unknown right");
        assert!(Users::default().load(&user("Ann", true), rid).is_err());
        let mut long = good.clone();
        long.push(0);
        assert!(Users::default().load(&long, rid).is_err());

        let mut twice = Users::default();
        twice.load(&good, rid).unwrap();
        twice.load(&right, rid).unwrap();
        twice.check(|table| table == 3).unwrap();
        assert!(twice.check(|_| false).is_err(), "no such table");
        assert!(twice.clone().load(&good, rid).is_err());
        assert!(twice.clone().load(&right, rid).is_err());
        let mut orphan = Users::default();
        orphan.load(&right, rid).unwrap();
        assert!(orphan.check(|_| true).is_err(), "no such user");
        let mut nobody = Users::default();
        nobody.load(&user("ann", false), rid).unwrap();
        assert!(nobody.check(|_| true).is_err(), "no administrator");
    }
}
