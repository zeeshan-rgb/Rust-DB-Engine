//! Views, triggers and functions (docs/phase13/ADVANCED_DESIGN.md §5 to §7): the catalog
//! records of file format 6, and the calls that make and drop them.
//!
//! A definition is kept as the SQL text it was made with. What it means, and whether
//! something else needs it, is decided in `rustdb-execution`.
//!
//! **Records.** All integers little-endian. Each starts with the marker `u32::MAX - 2`,
//! which is never a table id: kind u8 (1 view, 2 trigger, 3 function), id u32 (same counter
//! as table ids), table id u32 (a trigger's table, else 0), name (u16 length + bytes), text
//! (u16 length + bytes).

use std::collections::BTreeMap;
use std::sync::Arc;

use rustdb_common::{Error, Result};
use rustdb_storage::BufferPool;

use crate::catalog::{put_name, Catalog, Reader, MAX_CATALOG_RECORD_SIZE};
use crate::database::Database;
use crate::heap::{Chain, RowId};
use crate::types::{normalize_name, TableId};
use crate::users::SECURITY_MARKER;

pub(crate) const DEFINITION_MARKER: u32 = SECURITY_MARKER - 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DefinitionKind {
    View,
    Trigger,
    Function,
}

impl DefinitionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DefinitionKind::View => "view",
            DefinitionKind::Trigger => "trigger",
            DefinitionKind::Function => "function",
        }
    }

    fn code(self) -> u8 {
        self as u8 + 1
    }

    fn from_code(code: u8) -> Option<DefinitionKind> {
        let all = [
            DefinitionKind::View,
            DefinitionKind::Trigger,
            DefinitionKind::Function,
        ];
        all.into_iter().find(|kind| kind.code() == code)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    pub kind: DefinitionKind,
    pub id: u32,
    /// The table of a trigger; 0 for others.
    pub table: TableId,
    pub name: String,
    /// The whole CREATE statement, without its `;`.
    pub sql: String,
    catalog_rid: RowId,
}

/// All definitions, kept in memory with the catalog.
#[derive(Debug, Default, Clone)]
pub struct Definitions {
    by_name: BTreeMap<(DefinitionKind, String), Arc<Definition>>,
}

impl Definitions {
    /// Takes in a record read from the file. Returns its id.
    pub(crate) fn load(&mut self, bytes: &[u8], rid: RowId) -> Result<u32> {
        let bad = |why: &str| Error::Corrupt(format!("catalog record {rid} (definition): {why}"));
        let definition = decode(bytes, rid).ok_or_else(|| bad("malformed"))?;
        let what = definition.kind.as_str();
        if normalize_name(&definition.name, what).ok().as_deref() != Some(&definition.name) {
            return Err(bad("the name is not in normalized form"));
        }
        let id = definition.id;
        let key = (definition.kind, definition.name.clone());
        if self.by_name.insert(key, Arc::new(definition)).is_some() {
            return Err(bad("the name is defined twice"));
        }
        Ok(id)
    }

    /// Checks the definitions against the tables, once all records are read.
    pub(crate) fn check(
        &self,
        is_table: impl Fn(TableId) -> bool,
        has_table: impl Fn(&str) -> bool,
    ) -> Result<()> {
        for d in self.by_name.values() {
            let bad = match d.kind {
                DefinitionKind::Trigger => !is_table(d.table),
                DefinitionKind::View => d.table != 0 || has_table(&d.name),
                DefinitionKind::Function => d.table != 0,
            };
            if bad {
                return Err(Error::Corrupt(format!(
                    "{} {} does not fit the tables",
                    d.kind.as_str(),
                    d.name
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn is_view(&self, id: u32) -> bool {
        let views = |d: &&Arc<Definition>| d.kind == DefinitionKind::View && d.id == id;
        self.by_name.values().any(|d| views(&d))
    }

    /// Tables and views share their names.
    pub(crate) fn check_no_view(&self, name: &str) -> Result<()> {
        match self.get(DefinitionKind::View, name) {
            Some(_) => Err(Error::InvalidInput(format!("a view {name} already exists"))),
            None => Ok(()),
        }
    }

    pub fn get(&self, kind: DefinitionKind, name: &str) -> Option<&Arc<Definition>> {
        if self.by_name.is_empty() {
            return None;
        }
        self.by_name.get(&(kind, name.to_ascii_lowercase()))
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    /// All of one kind in the order they were made: each after those it needs.
    pub fn in_order(&self, kind: DefinitionKind) -> Vec<&Arc<Definition>> {
        let mut all: Vec<_> = self.of_kind(kind).collect();
        all.sort_by_key(|d| d.id);
        all
    }

    /// All of one kind, sorted by name.
    pub fn of_kind(&self, kind: DefinitionKind) -> impl Iterator<Item = &Arc<Definition>> {
        self.by_name.values().filter(move |d| d.kind == kind)
    }
}

fn encode(d: &Definition) -> Vec<u8> {
    let mut out = DEFINITION_MARKER.to_le_bytes().to_vec();
    out.push(d.kind.code());
    out.extend_from_slice(&d.id.to_le_bytes());
    out.extend_from_slice(&d.table.to_le_bytes());
    put_name(&mut out, &d.name);
    put_name(&mut out, &d.sql);
    out
}

fn decode(bytes: &[u8], rid: RowId) -> Option<Definition> {
    let mut r = Reader::new(bytes);
    if r.u32()? != DEFINITION_MARKER {
        return None;
    }
    let definition = Definition {
        kind: DefinitionKind::from_code(r.u8()?)?,
        id: r.u32()?,
        table: r.u32()?,
        name: r.name()?,
        sql: r.name()?,
        catalog_rid: rid,
    };
    (r.at_end() && definition.id != 0 && !definition.sql.is_empty()).then_some(definition)
}

fn delete(pool: &mut BufferPool, d: &Definition) -> Result<()> {
    if Chain::CATALOG.delete(pool, d.catalog_rid)? {
        Ok(())
    } else {
        Err(Error::Corrupt(format!(
            "the record of {} {} is missing",
            d.kind.as_str(),
            d.name
        )))
    }
}

impl Catalog {
    pub(crate) fn definitions_mut(&mut self) -> &mut Definitions {
        Arc::make_mut(&mut self.definitions)
    }

    pub(crate) fn remove_triggers_of(
        &mut self,
        pool: &mut BufferPool,
        table: TableId,
    ) -> Result<()> {
        let triggers = self.definitions.of_kind(DefinitionKind::Trigger);
        let gone: Vec<_> = triggers.filter(|d| d.table == table).cloned().collect();
        for d in gone {
            delete(pool, &d)?;
            let key = (d.kind, d.name.clone());
            self.definitions_mut().by_name.remove(&key);
        }
        Ok(())
    }
}

/// Views, triggers and functions.
impl Database {
    pub fn definitions(&self) -> &Arc<Definitions> {
        &self.catalog.definitions
    }

    /// A view by name (case-insensitive).
    pub fn view(&self, name: &str) -> Option<&Arc<Definition>> {
        self.catalog.definitions.get(DefinitionKind::View, name)
    }

    /// Keeps a definition. `table` is a trigger's. The caller has checked what `sql` says.
    pub fn create_definition(
        &mut self,
        kind: DefinitionKind,
        name: &str,
        table: Option<&str>,
        sql: &str,
    ) -> Result<()> {
        let what = kind.as_str();
        let name = normalize_name(name, what)?;
        if self.catalog.definitions.get(kind, &name).is_some() {
            return Err(Error::InvalidInput(format!("{what} {name} already exists")));
        }
        if kind == DefinitionKind::View && self.catalog.get(&name).is_ok() {
            return Err(Error::InvalidInput(format!(
                "a table {name} already exists"
            )));
        }
        let table = match table {
            Some(table) => self.catalog.get(table)?.schema.id,
            None => 0,
        };
        let size = 4 + 1 + 4 + 4 + 2 + name.len() + 2 + sql.len();
        if size > MAX_CATALOG_RECORD_SIZE {
            return Err(Error::InvalidInput(format!(
                "the definition of {what} {name} is {size} bytes long; it can have at most \
                 {MAX_CATALOG_RECORD_SIZE}"
            )));
        }
        self.atomic(|db| {
            let mut definition = Definition {
                kind,
                id: db.catalog.take_id()?,
                table,
                name: name.clone(),
                sql: sql.into(),
                catalog_rid: RowId {
                    page: rustdb_storage::PageId(0),
                    slot: 0,
                    generation: 0,
                },
            };
            let bytes = encode(&definition);
            definition.catalog_rid = db.catalog.insert_record(&mut db.pool, &bytes)?;
            let all = &mut db.catalog.definitions_mut().by_name;
            all.insert((kind, name), Arc::new(definition));
            Ok(())
        })
    }

    /// Drops a definition, and the rights on a view.
    pub fn drop_definition(&mut self, kind: DefinitionKind, name: &str) -> Result<()> {
        let found = self.catalog.definitions.get(kind, name).cloned();
        let d = found
            .ok_or_else(|| Error::InvalidInput(format!("no {} named {name}", kind.as_str())))?;
        self.atomic(|db| {
            delete(&mut db.pool, &d)?;
            let key = (kind, d.name.clone());
            db.catalog.definitions_mut().by_name.remove(&key);
            let users = db.catalog.users_mut();
            users.remove_rights(&mut db.pool, |_, id| id == d.id)
        })
    }
}
