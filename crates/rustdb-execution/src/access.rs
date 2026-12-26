//! Who a session works for, and what its statements may touch
//! (docs/phase10/SECURITY_DESIGN.md §4).
//!
//! Two layers: [`needs`] walks the syntax tree and lists every table a statement names,
//! with the rights that takes; then the binder only gets to see the tables on that list
//! ([`Allowed`]). A place the walk missed makes the statement fail, not leak.

use std::collections::BTreeMap;
use std::sync::Arc;

use rustdb_catalog::{Database, IndexInfo, Rights, TableSchema, TableStatistics, Users};
use rustdb_common::{Error, Result};
use rustdb_sql::ast::{CallArgs, JoinKind};
use rustdb_sql::{Expr, InSet, InsertSource, Select, SelectItem, Statement};

use crate::binder::Schemas;

/// Who a session works for.
#[derive(Clone, Default)]
pub(crate) enum Identity {
    /// Whoever opened the file: may do everything.
    #[default]
    Owner,
    /// A client that has not logged in: may do everything while there are no users.
    Guest,
    User {
        id: u32,
        name: String,
        /// As it was at login: a new password ends the session's rights.
        password_hash: String,
    },
}

/// What an identity may do right now.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Power {
    Everything,
    /// What the user with this id was granted.
    Granted(u32),
}

impl Identity {
    /// For the audit log.
    pub(crate) fn name(&self) -> &str {
        match self {
            Identity::Owner => "(owner)",
            Identity::Guest => "(no login)",
            Identity::User { name, .. } => name,
        }
    }

    pub(crate) fn power(&self, db: &Database) -> Result<Power> {
        self.power_among(db.users_shared())
    }

    pub(crate) fn power_among(&self, users: &Users) -> Result<Power> {
        let denied = |why: String| Err(Error::Denied(why));
        match self {
            Identity::Owner => Ok(Power::Everything),
            Identity::Guest if users.is_empty() => Ok(Power::Everything),
            Identity::Guest => {
                denied("this database has users now: connect again to log in".into())
            }
            Identity::User {
                id,
                name,
                password_hash,
            } => match users.get(name) {
                Ok(user) if user.id != *id => denied(format!("user {name} was dropped")),
                Ok(user) if user.password_hash != *password_hash => denied(format!(
                    "user {name} has a new password: connect again to log in"
                )),
                Ok(user) if user.admin => Ok(Power::Everything),
                Ok(user) => Ok(Power::Granted(user.id)),
                Err(_) => denied(format!("user {name} was dropped")),
            },
        }
    }
}

impl Power {
    pub(crate) fn need_admin(self, what: &str) -> Result<()> {
        match self {
            Power::Everything => Ok(()),
            Power::Granted(_) => Err(Error::Denied(format!("only administrators may {what}"))),
        }
    }

    /// Whether to show that the table exists.
    pub(crate) fn sees(self, db: &Database, table: &TableSchema) -> bool {
        match self {
            Power::Everything => true,
            Power::Granted(user) => !db.rights(user, table.id).is_none(),
        }
    }

    /// Checks a statement. The binder must use the answer as its tables.
    pub(crate) fn check<'a>(self, statement: &Statement, db: &'a Database) -> Result<Allowed<'a>> {
        let Power::Granted(user) = self else {
            return Ok(Allowed { db, tables: None });
        };
        let tables = match needs(statement) {
            Needs::Tables(tables) => tables,
            Needs::Admin(what) => return self.need_admin(what).map(|()| unreachable!()),
        };
        for (name, needed) in &tables {
            let table = Database::table(db, name).ok();
            let has = table.map_or(Rights::NONE, |t| db.rights(user, t.id));
            let missing = needed.without(has);
            if !missing.is_none() {
                // The same words for a table that does not exist.
                return Err(Error::Denied(format!(
                    "{missing} on table {name} (or there is no such table)"
                )));
            }
        }
        Ok(Allowed {
            db,
            tables: Some(tables),
        })
    }
}

/// The database, as far as a statement may see it.
pub(crate) struct Allowed<'a> {
    db: &'a Database,
    /// `None`: all.
    tables: Option<BTreeMap<String, Rights>>,
}

impl Allowed<'_> {
    fn sees(&self, name: &str) -> bool {
        self.tables.as_ref().is_none_or(|t| t.contains_key(name))
    }
}

impl Schemas for Allowed<'_> {
    fn table(&self, name: &str) -> Option<&TableSchema> {
        self.sees(name)
            .then(|| Schemas::table(self.db, name))
            .flatten()
    }

    fn indexes(&self, name: &str) -> Vec<IndexInfo> {
        if self.sees(name) {
            Schemas::indexes(self.db, name)
        } else {
            Vec::new()
        }
    }

    fn statistics(&self, name: &str) -> Option<Arc<TableStatistics>> {
        self.sees(name)
            .then(|| Schemas::statistics(self.db, name))
            .flatten()
    }
}

/// What a statement takes.
#[derive(Debug, PartialEq)]
enum Needs {
    /// Being an administrator, to do this.
    Admin(&'static str),
    /// These rights on these tables.
    Tables(BTreeMap<String, Rights>),
}

fn needs(statement: &Statement) -> Needs {
    let mut walk = Walk::default();
    // Every kind of statement is listed, so that a new one cannot be forgotten.
    match statement {
        Statement::Select(select) | Statement::ExplainAnalyze(select) => walk.select(select),
        Statement::Explain(inner) => return needs(inner),
        Statement::Insert {
            table,
            columns: _,
            source,
        } => {
            walk.table(table, Rights::INSERT);
            match source {
                InsertSource::Values(rows) => rows.iter().flatten().for_each(|e| walk.expr(e)),
                InsertSource::Select(select) => walk.select(select),
            }
        }
        Statement::Update {
            table,
            assignments,
            filter,
        } => {
            walk.table(table, Rights::UPDATE.and(Rights::SELECT));
            assignments.iter().for_each(|(_, e)| walk.expr(e));
            filter.iter().for_each(|e| walk.expr(e));
        }
        Statement::Delete { table, filter } => {
            walk.table(table, Rights::DELETE.and(Rights::SELECT));
            filter.iter().for_each(|e| walk.expr(e));
        }
        Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::ShowGrants
        | Statement::ShowTables
        | Statement::ShowColumns { .. }
        | Statement::ShowIndexes { .. } => {}
        Statement::CreateDatabase { .. } => return Needs::Admin("create databases"),
        Statement::CreateTable { .. } | Statement::DropTable { .. } => {
            return Needs::Admin("create and drop tables")
        }
        Statement::CreateIndex { .. }
        | Statement::DropIndex { .. }
        | Statement::Reindex { .. }
        | Statement::Analyze { .. } => return Needs::Admin("change indexes and statistics"),
        Statement::CreateUser { .. }
        | Statement::SetPassword { .. }
        | Statement::DropUser { .. }
        | Statement::Grant { .. }
        | Statement::Revoke { .. }
        | Statement::ShowUsers => return Needs::Admin("manage users"),
        Statement::Backup { .. }
        | Statement::ShowStatus
        | Statement::ShowSessions
        | Statement::StopSession { .. } => return Needs::Admin("manage the server"),
    }
    Needs::Tables(walk.0)
}

#[derive(Default)]
struct Walk(BTreeMap<String, Rights>);

impl Walk {
    fn table(&mut self, name: &str, rights: Rights) {
        let needed = self.0.entry(name.to_ascii_lowercase()).or_default();
        *needed = needed.and(rights);
    }

    // The patterns name every field, so that a new one cannot be forgotten.
    fn select(&mut self, select: &Select) {
        let Select {
            items,
            from,
            filter,
            group_by: _,
            having,
            order_by: _,
            limit: _,
        } = select;
        self.table(&from.table.name, Rights::SELECT);
        for join in &from.joins {
            self.table(&join.table.name, Rights::SELECT);
            match &join.kind {
                JoinKind::Inner(on) | JoinKind::Left(on) => self.expr(on),
                JoinKind::Cross => {}
            }
        }
        for item in items {
            match item {
                SelectItem::Wildcard | SelectItem::TableWildcard(_) => {}
                SelectItem::Expr { expr, alias: _ } => self.expr(expr),
            }
        }
        filter.iter().chain(having).for_each(|e| self.expr(e));
    }

    // As deep as the parser lets expressions be, so the stack is large enough.
    fn expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Literal(_) | Expr::Column(_) => {}
            Expr::Unary { op: _, expr } | Expr::IsNull { expr, negated: _ } => self.expr(expr),
            Expr::Binary { op: _, left, right } => {
                self.expr(left);
                self.expr(right);
            }
            Expr::Call { name: _, args } => match args {
                CallArgs::Star => {}
                CallArgs::List(args) => args.iter().for_each(|e| self.expr(e)),
            },
            Expr::Subquery(select) | Expr::Exists(select) => self.select(select),
            Expr::In {
                expr,
                set,
                negated: _,
            } => {
                self.expr(expr);
                match set {
                    InSet::Subquery(select) => self.select(select),
                    InSet::List(values) => values.iter().for_each(|e| self.expr(e)),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `SELECT on a; INSERT on b`.
    fn needed(sql: &str) -> String {
        match needs(&rustdb_sql::parse(sql).unwrap()[0]) {
            Needs::Admin(_) => "admin".into(),
            Needs::Tables(tables) => tables
                .iter()
                .map(|(table, rights)| format!("{rights} on {table}"))
                .collect::<Vec<_>>()
                .join("; "),
        }
    }

    #[test]
    fn every_place_a_table_can_stand() {
        for (sql, expected) in [
            ("SELECT * FROM A", "SELECT on a"),
            (
                "SELECT x.n FROM a x JOIN b ON x.n = b.n LEFT JOIN c ON TRUE CROSS JOIN d",
                "SELECT on a; SELECT on b; SELECT on c; SELECT on d",
            ),
            (
                "SELECT (SELECT 1 FROM b), -(SELECT 1 FROM c) + 1 FROM a \
                 WHERE NOT EXISTS (SELECT 1 FROM d WHERE n IN (SELECT n FROM e))",
                "SELECT on a; SELECT on b; SELECT on c; SELECT on d; SELECT on e",
            ),
            (
                "SELECT n, SUM((SELECT 1 FROM b)) FROM a GROUP BY n \
                 HAVING COUNT(*) IN (1, (SELECT 1 FROM c)) ORDER BY n",
                "SELECT on a; SELECT on b; SELECT on c",
            ),
            (
                "SELECT 1 FROM a JOIN b ON (SELECT 1 FROM c) IS NULL",
                "SELECT on a; SELECT on b; SELECT on c",
            ),
            (
                "INSERT INTO a VALUES (1, (SELECT 1 FROM b))",
                "INSERT on a; SELECT on b",
            ),
            (
                "INSERT INTO a SELECT * FROM a JOIN b ON TRUE",
                "SELECT, INSERT on a; SELECT on b",
            ),
            (
                "UPDATE a SET n = (SELECT 1 FROM b) WHERE n > (SELECT 1 FROM c)",
                "SELECT, UPDATE on a; SELECT on b; SELECT on c",
            ),
            (
                "DELETE FROM a WHERE n IN (SELECT 1 FROM b)",
                "SELECT, DELETE on a; SELECT on b",
            ),
            ("EXPLAIN DELETE FROM a", "SELECT, DELETE on a"),
            ("EXPLAIN ANALYZE SELECT * FROM a", "SELECT on a"),
            ("BEGIN", ""),
            ("CREATE TABLE a (n INTEGER)", "admin"),
            ("DROP TABLE a", "admin"),
            ("CREATE INDEX i ON a (n)", "admin"),
            ("DROP INDEX i", "admin"),
            ("REINDEX a", "admin"),
            ("ANALYZE", "admin"),
            ("GRANT ALL ON a TO b", "admin"),
            ("SHOW USERS", "admin"),
        ] {
            assert_eq!(needed(sql), expected, "{sql}");
        }
    }

    /// The second layer: were the walk to forget a table, the binder would not find it.
    #[test]
    fn the_binder_sees_only_what_was_checked() {
        let path = std::env::temp_dir().join(format!("rustdb-access-{}.rdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut db = Database::create(&path).unwrap();
        for name in ["a", "b"] {
            let n = rustdb_catalog::Column::new("n", rustdb_catalog::DataType::Integer);
            db.create_table(name, vec![n.primary_key()]).unwrap();
        }
        db.analyze(None).unwrap();
        let tables = BTreeMap::from([("a".to_string(), Rights::SELECT)]);
        let some = Allowed {
            db: &db,
            tables: Some(tables),
        };
        let all = Allowed {
            db: &db,
            tables: None,
        };
        for (allowed, name, seen) in [
            (&some, "a", true),
            (&some, "b", false),
            (&all, "b", true),
            (&all, "c", false),
        ] {
            assert_eq!(allowed.table(name).is_some(), seen);
            assert_eq!(!allowed.indexes(name).is_empty(), seen);
            assert_eq!(allowed.statistics(name).is_some(), seen);
        }
        db.close().unwrap();
        let _ = std::fs::remove_file(path.with_extension("rdb-wal"));
        std::fs::remove_file(path).unwrap();
    }
}
