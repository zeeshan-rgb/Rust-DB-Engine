//! What a statement names, and how deep its expressions are.

use std::collections::{BTreeMap, BTreeSet};

use rustdb_catalog::Rights;
use rustdb_sql::ast::{CallArgs, JoinKind, TriggerAction};
use rustdb_sql::{Expr, InSet, InsertSource, Select, SelectItem, Statement};

/// The tables and views a statement names, each with what it does to them, and the
/// functions it calls. Names are in lower case.
#[derive(Default)]
pub(crate) struct Names {
    pub tables: BTreeMap<String, Rights>,
    pub functions: BTreeSet<String>,
}

impl Names {
    fn table(&mut self, name: &str, rights: Rights) {
        let needed = self.tables.entry(name.to_ascii_lowercase()).or_default();
        *needed = needed.and(rights);
    }

    /// Adds what a SELECT, INSERT, UPDATE or DELETE names, or the definition of a view,
    /// trigger or function. False for any other statement.
    pub fn add(&mut self, statement: &Statement) -> bool {
        match statement {
            Statement::Select(select) => self.select(select),
            Statement::Insert {
                table,
                columns: _,
                source,
            } => {
                self.table(table, Rights::INSERT);
                match source {
                    InsertSource::Values(rows) => rows.iter().flatten().for_each(|e| self.expr(e)),
                    InsertSource::Select(select) => self.select(select),
                }
            }
            Statement::Update {
                table,
                assignments,
                filter,
            } => {
                self.table(table, Rights::UPDATE.and(Rights::SELECT));
                assignments.iter().for_each(|(_, e)| self.expr(e));
                filter.iter().for_each(|e| self.expr(e));
            }
            Statement::Delete { table, filter } => {
                self.table(table, Rights::DELETE.and(Rights::SELECT));
                filter.iter().for_each(|e| self.expr(e));
            }
            Statement::CreateView { name: _, select } => self.select(select),
            Statement::CreateFunction(function) => self.expr(&function.body),
            Statement::CreateTrigger(trigger) => {
                self.table(&trigger.table, Rights::SELECT);
                trigger.when.iter().for_each(|e| self.expr(e));
                match &trigger.action {
                    TriggerAction::Raise(_) => {}
                    TriggerAction::Statement(statement) => return self.add(statement),
                }
            }
            _ => return false,
        }
        true
    }

    // The patterns name every field, so that a new one cannot be forgotten.
    pub fn select(&mut self, select: &Select) {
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
            Expr::Unary { op: _, expr }
            | Expr::IsNull { expr, negated: _ }
            | Expr::Cast { expr, to: _ } => self.expr(expr),
            Expr::Binary { op: _, left, right } => {
                self.expr(left);
                self.expr(right);
            }
            Expr::Call { name, args } => {
                self.functions.insert(name.to_ascii_lowercase());
                match args {
                    CallArgs::Star => {}
                    CallArgs::List(args) => args.iter().for_each(|e| self.expr(e)),
                }
            }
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

/// How many levels `expr` has, those of its subqueries included.
pub(crate) fn height(expr: &Expr) -> usize {
    let most = |all: &[Expr]| all.iter().map(height).max().unwrap_or(0);
    1 + match expr {
        Expr::Literal(_) | Expr::Column(_) => 0,
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            height(expr)
        }
        Expr::Binary { left, right, .. } => height(left).max(height(right)),
        Expr::Call { args, .. } => match args {
            CallArgs::Star => 0,
            CallArgs::List(args) => most(args),
        },
        // A query takes more of the stack than one level of an expression.
        Expr::Subquery(select) | Expr::Exists(select) => 4 + select_height(select),
        Expr::In { expr, set, .. } => height(expr).max(match set {
            InSet::Subquery(select) => 4 + select_height(select),
            InSet::List(values) => most(values),
        }),
    }
}

/// The height of the tallest expression of a SELECT.
pub(crate) fn select_height(select: &Select) -> usize {
    let items = select.items.iter().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr),
        SelectItem::Wildcard | SelectItem::TableWildcard(_) => None,
    });
    let ons = select.from.joins.iter().filter_map(|j| match &j.kind {
        JoinKind::Inner(on) | JoinKind::Left(on) => Some(on),
        JoinKind::Cross => None,
    });
    let all = items.chain(ons).chain(&select.filter).chain(&select.having);
    all.map(height).max().unwrap_or(0)
}
