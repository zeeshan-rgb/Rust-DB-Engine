//! Phase 4b part 2, step 2: binding joins. Every rule of the JOIN design note §4,
//! with its message, against three tables. Columns print as `#position` in the joined
//! row: orders (#0 id, #1 customer, #2 amount), then the next table's columns.

use rustdb_catalog::{Column, DataType, TableSchema};
use rustdb_common::Error;
use rustdb_execution::{bind, BoundJoin, BoundSelect, BoundStatement, JoinKind};

fn schemas() -> Vec<TableSchema> {
    let table = |id, name: &str, columns| TableSchema {
        id,
        name: name.into(),
        columns,
    };
    vec![
        table(
            1,
            "orders",
            vec![
                Column::new("id", DataType::Integer).primary_key(),
                Column::new("customer", DataType::Integer),
                Column::new("amount", DataType::Integer),
            ],
        ),
        table(
            2,
            "customers",
            vec![
                Column::new("id", DataType::Integer).primary_key(),
                Column::new("name", DataType::Text).not_null(),
                Column::new("city", DataType::Text),
            ],
        ),
        table(
            3,
            "staff",
            vec![
                Column::new("id", DataType::Integer).primary_key(),
                Column::new("name", DataType::Text),
                Column::new("boss", DataType::Integer),
            ],
        ),
    ]
}

fn bind_sql(sql: &str) -> Result<BoundStatement, Error> {
    let statement = &rustdb_sql::parse(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))[0];
    bind(statement, &schemas())
}

fn select(sql: &str) -> BoundSelect {
    match bind_sql(sql) {
        Ok(BoundStatement::Select(s)) => s,
        other => panic!("{sql}: {other:?}"),
    }
}

/// The message of the InvalidInput error `sql` must give.
fn invalid(sql: &str) -> String {
    match bind_sql(sql) {
        Err(Error::InvalidInput(message)) => message,
        other => panic!("{sql} should be invalid input, got {other:?}"),
    }
}

fn names(s: &BoundSelect) -> Vec<&str> {
    s.columns.iter().map(|c| c.name.as_str()).collect()
}

fn exprs(s: &BoundSelect) -> Vec<String> {
    s.columns.iter().map(|c| c.expr.to_string()).collect()
}

const JOINED: &str = "FROM orders o JOIN customers c ON c.id = o.customer";

#[test]
fn the_joined_row_is_the_tables_side_by_side() {
    let s = select(&format!("SELECT o.id, c.name, amount, city {JOINED}"));
    assert_eq!(exprs(&s), ["#0", "#4", "#2", "#5"]);
    assert_eq!(names(&s), ["id", "name", "amount", "city"]);
    assert_eq!(s.columns[1].data_type, Some(DataType::Text));
    assert_eq!(s.from.table, "orders");
    assert_eq!(s.from.joins.len(), 1);
    assert_eq!(s.from.joins[0].kind, JoinKind::Inner);
    assert_eq!(s.from.joins[0].table, "customers");
    assert_eq!(
        s.from.joins[0].on.as_ref().unwrap().to_string(),
        "(#3 = #1)"
    );

    // Three tables, every kind of join; ON sees the tables so far.
    let s = select(
        "SELECT s.name FROM orders o LEFT JOIN customers c ON c.id = o.customer \
         CROSS JOIN staff s WHERE s.boss = c.id",
    );
    assert_eq!(exprs(&s), ["#7"]);
    assert_eq!(s.filter.unwrap().to_string(), "(#8 = #3)");
    let kinds: Vec<JoinKind> = s.from.joins.iter().map(|j| j.kind).collect();
    assert_eq!(kinds, [JoinKind::Left, JoinKind::Cross]);
    assert_eq!(s.from.joins[1].on, None);

    // One table binds as it always did.
    let from = select("SELECT id FROM orders").from;
    assert_eq!((from.table.as_str(), from.joins.len()), ("orders", 0));
}

#[test]
fn star_and_table_star() {
    let s = select(&format!("SELECT * {JOINED}"));
    assert_eq!(
        names(&s),
        ["id", "customer", "amount", "id", "name", "city"]
    );
    assert_eq!(exprs(&s), ["#0", "#1", "#2", "#3", "#4", "#5"]);
    let s = select(&format!("SELECT c.*, o.amount AS paid {JOINED}"));
    assert_eq!(names(&s), ["id", "name", "city", "paid"]);
    assert_eq!(exprs(&s), ["#3", "#4", "#5", "#2"]);
    assert_eq!(
        invalid(&format!("SELECT x.* {JOINED}")),
        "no table named x in FROM"
    );
    assert_eq!(
        invalid(&format!("SELECT c.*, COUNT(*) {JOINED}")),
        "SELECT c.* cannot be used with GROUP BY or aggregates: name the columns"
    );
}

#[test]
fn names_that_are_unknown_or_ambiguous() {
    for (sql, message) in [
        (
            format!("SELECT id {JOINED}"),
            "column id is ambiguous: o.id or c.id",
        ),
        (
            "SELECT name FROM customers JOIN staff ON staff.boss = customers.id".into(),
            "column name is ambiguous: customers.name or staff.name",
        ),
        (
            format!("SELECT nope {JOINED}"),
            "no table in FROM has a column named nope",
        ),
        (
            format!("SELECT c.nope {JOINED}"),
            "table c has no column named nope",
        ),
        (format!("SELECT z.id {JOINED}"), "no table named z in FROM"),
        // Once aliased, a table is known only by its alias (decision D4).
        (
            format!("SELECT customers.name {JOINED}"),
            "no table named customers in FROM (it is called c here)",
        ),
        (
            "SELECT * FROM orders JOIN nope ON TRUE".into(),
            "no table named nope",
        ),
        // One table: the Phase 4 message.
        (
            "SELECT nope FROM orders".into(),
            "table orders has no column named nope",
        ),
        (
            "SELECT nope FROM orders o".into(),
            "table o has no column named nope",
        ),
    ] {
        assert_eq!(invalid(&sql), message, "{sql}");
    }
}

#[test]
fn each_table_in_from_needs_its_own_name() {
    assert_eq!(
        invalid("SELECT * FROM staff JOIN staff ON staff.boss = staff.id"),
        "table staff appears twice in FROM: give each an alias"
    );
    assert_eq!(
        invalid("SELECT * FROM staff s JOIN customers s ON TRUE"),
        "two tables in FROM are called s: give each its own alias"
    );
    assert_eq!(
        invalid("SELECT * FROM customers JOIN staff customers ON TRUE"),
        "two tables in FROM are called customers: give each its own alias"
    );
    // A self-join, with one alias or two.
    let s = select("SELECT staff.name, b.name FROM staff JOIN staff b ON b.id = staff.boss");
    assert_eq!(exprs(&s), ["#1", "#4"]);
    assert_eq!(
        s.from.joins[0].on.as_ref().unwrap().to_string(),
        "(#3 = #2)"
    );
    let s = select("SELECT e.name, m.name AS boss FROM staff e LEFT JOIN staff m ON m.id = e.boss");
    assert_eq!(names(&s), ["name", "boss"]);
}

#[test]
fn on_conditions() {
    // ON cannot use a table joined after it, by name or through an unqualified column.
    assert_eq!(
        invalid(
            "SELECT * FROM orders o JOIN customers c ON c.id = s.boss \
             JOIN staff s ON s.id = o.id"
        ),
        "table s is joined after this ON condition, so the condition cannot use it"
    );
    assert_eq!(
        invalid("SELECT * FROM orders o JOIN customers c ON boss = 1 JOIN staff s ON TRUE"),
        "column boss belongs to table s, which is joined after this ON condition"
    );
    // ON is BOOLEAN, well-typed and holds no aggregate.
    assert_eq!(
        invalid("SELECT * FROM orders o JOIN customers c ON c.name"),
        "type error: ON needs a BOOLEAN, but c.name is TEXT"
    );
    assert!(
        invalid("SELECT * FROM orders o JOIN customers c ON c.name = o.id")
            .contains("cannot compare TEXT with INTEGER")
    );
    assert_eq!(
        invalid("SELECT COUNT(*) FROM orders o JOIN customers c ON COUNT(*) > 1"),
        "aggregates are not allowed in ON: COUNT(*)"
    );
    // ON NULL and ON a comparison are fine; a later WHERE sees every table.
    let s = select(&format!(
        "SELECT o.id {JOINED} CROSS JOIN staff s WHERE s.id = o.id"
    ));
    assert_eq!(s.filter.unwrap().to_string(), "(#6 = #0)");
    assert!(select("SELECT o.id FROM orders o JOIN customers c ON NULL")
        .from
        .joins[0]
        .on
        .is_some());
}

#[test]
fn grouping_over_a_join() {
    let s = select(
        "SELECT c.name, COUNT(o.id) AS n, SUM(o.amount) FROM customers c \
         LEFT JOIN orders o ON o.customer = c.id GROUP BY c.name HAVING COUNT(o.id) > 1 \
         ORDER BY n DESC, c.name",
    );
    let g = s.grouping.as_ref().unwrap();
    assert_eq!(g.keys, [1]);
    let aggregates: Vec<String> = g.aggregates.iter().map(|a| a.to_string()).collect();
    assert_eq!(aggregates, ["COUNT(#3)", "SUM(#5)"]);
    assert_eq!(exprs(&s), ["#0", "#1", "#2"]);
    let keys: Vec<String> = s.order_by.iter().map(|k| k.expr.to_string()).collect();
    assert_eq!(keys, ["#1", "#0"]);
    // The same column written two ways is one GROUP BY column.
    assert_eq!(
        invalid(&format!("SELECT COUNT(*) {JOINED} GROUP BY c.name, name")),
        "column name is listed twice in GROUP BY"
    );
    assert_eq!(
        invalid(&format!("SELECT c.city, COUNT(*) {JOINED} GROUP BY c.name")),
        "column c.city must be in GROUP BY or inside an aggregate"
    );
    assert_eq!(
        invalid(&format!(
            "SELECT COUNT(*) {JOINED} GROUP BY c.name ORDER BY o.id"
        )),
        "ORDER BY o.id: in a grouped SELECT, ORDER BY names a GROUP BY column or a \
         select-list alias"
    );
}

#[test]
fn order_by_over_a_join() {
    // A qualified name is always a column; an unqualified alias wins over a column.
    let s = select(&format!(
        "SELECT o.amount AS id {JOINED} ORDER BY id, c.id DESC"
    ));
    let keys: Vec<String> = s.order_by.iter().map(|k| k.expr.to_string()).collect();
    assert_eq!(keys, ["#2", "#3"]);
    assert!(s.order_by[1].descending);
    // After t.*, the alias still finds its own output column.
    let s = select(&format!(
        "SELECT c.*, o.amount AS paid {JOINED} ORDER BY paid"
    ));
    assert_eq!(s.order_by[0].expr.to_string(), "#2");
    // Two result columns named id: ORDER BY id is a column name, and ambiguous.
    assert_eq!(
        invalid(&format!("SELECT o.id, c.id {JOINED} ORDER BY id")),
        "column id is ambiguous: o.id or c.id"
    );
    assert_eq!(
        invalid(&format!("SELECT o.id {JOINED} ORDER BY x.id")),
        "no table named x in FROM"
    );
}

#[test]
fn update_and_delete_accept_their_own_table_name() {
    // UPDATE and DELETE keep one table (decision D8); `t.c` with that table works.
    match bind_sql("UPDATE orders SET amount = orders.amount + 1 WHERE orders.id = 1").unwrap() {
        BoundStatement::Update { filter, .. } => {
            assert_eq!(filter.unwrap().to_string(), "(#0 = 1)")
        }
        other => panic!("{other:?}"),
    }
    match bind_sql("DELETE FROM orders WHERE x.id = 1") {
        Err(Error::InvalidInput(m)) => assert_eq!(m, "no table named x in FROM"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn joins_are_recorded_in_order() {
    let s = select(
        "SELECT * FROM staff a JOIN staff b ON b.id = a.boss LEFT JOIN staff c ON c.id = b.boss",
    );
    assert_eq!(
        s.from
            .joins
            .iter()
            .map(|j| j.table.as_str())
            .collect::<Vec<_>>(),
        ["staff", "staff"]
    );
    let on: Vec<String> = s
        .from
        .joins
        .iter()
        .map(|BoundJoin { on, .. }| on.as_ref().unwrap().to_string())
        .collect();
    assert_eq!(on, ["(#3 = #2)", "(#6 = #5)"]);
    assert_eq!(s.columns.len(), 9);
}
