//! A database as an SQL script (docs/phase11/BACKUP_DESIGN.md §4).

use std::io::Write;

use rustdb_common::Result;

use crate::catalog::IndexInfo;
use crate::database::Database;
use crate::definitions::DefinitionKind;
use crate::types::{TableSchema, Value};

/// Rows of one INSERT statement, at most.
const ROWS: usize = 100;
/// It also ends after this many bytes.
const BYTES: usize = 64 * 1024;

/// The CREATE INDEX statement of an index that is not a PRIMARY KEY's.
pub fn create_index_sql(table: &TableSchema, index: &IndexInfo) -> String {
    let columns: Vec<&str> = index
        .columns
        .iter()
        .map(|&c| table.columns[c].name.as_str())
        .collect();
    let unique = if index.unique { "UNIQUE " } else { "" };
    let kind = if index.fulltext { "FULLTEXT " } else { unique };
    format!(
        "CREATE {kind}INDEX {} ON {} ({})",
        index.name,
        table.name,
        columns.join(", ")
    )
}

impl Database {
    /// Writes statements that make the same tables, rows, indexes, views, triggers and
    /// functions again. Users and rights are left out.
    pub fn dump(&mut self, out: &mut dyn Write) -> Result<()> {
        writeln!(
            out,
            "-- A RustDB database as SQL, without users and rights."
        )?;
        self.dump_definitions(DefinitionKind::Function, out)?;
        let mut tables: Vec<TableSchema> = self.tables().into_iter().cloned().collect();
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        for table in tables {
            writeln!(out, "\nCREATE TABLE {table};")?;
            // Before the rows: making the index of a big table at once can take more
            // pages than one transaction may change.
            for index in self.table_indexes(&table.name)? {
                if !index.primary {
                    writeln!(out, "{};", create_index_sql(&table, &index))?;
                }
            }
            self.dump_rows(&table.name, out)?;
        }
        let analyzed: Vec<String> = self
            .tables()
            .into_iter()
            .filter(|t| self.catalog.statistics(t.id).is_some())
            .map(|t| t.name.clone())
            .collect();
        for table in analyzed {
            writeln!(out, "ANALYZE {table};")?;
        }
        self.dump_definitions(DefinitionKind::View, out)?;
        // Last, so that the rows above do not set them off.
        self.dump_definitions(DefinitionKind::Trigger, out)?;
        Ok(())
    }

    fn dump_definitions(&self, kind: DefinitionKind, out: &mut dyn Write) -> Result<()> {
        for definition in self.definitions().in_order(kind) {
            writeln!(out, "\n{};", definition.sql)?;
        }
        Ok(())
    }

    fn dump_rows(&mut self, table: &str, out: &mut dyn Write) -> Result<()> {
        let mut scan = self.scan(table)?;
        let mut statement = String::new();
        let mut rows = 0;
        while let Some((_, row)) = scan.next(self)? {
            // The shell looks at a statement again for each of its lines, so a row with
            // line breaks gets a statement of its own.
            let lines = row
                .iter()
                .any(|v| matches!(v, Value::Text(text) if text.contains('\n')));
            if rows > 0 && (lines || rows == ROWS || statement.len() > BYTES) {
                writeln!(out, "{statement};")?;
                rows = 0;
            }
            if rows == 0 {
                statement = format!("INSERT INTO {table} VALUES ");
            } else {
                statement.push_str(", ");
            }
            let values: Vec<String> = row.iter().map(Value::to_string).collect();
            statement.push_str(&format!("({})", values.join(", ")));
            rows = if lines { ROWS } else { rows + 1 };
        }
        if rows > 0 {
            writeln!(out, "{statement};")?;
        }
        Ok(())
    }
}
