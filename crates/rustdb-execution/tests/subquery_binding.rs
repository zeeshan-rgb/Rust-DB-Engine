//! Phase 4b part 3, step 3: binding subqueries and IN lists. Every rule of the
//! subquery design note §4, with its message. Columns print as `#position`, an outer
//! query's column as `outer #position` (`outer(2) #position` two queries out), and a
//! subquery as `$id`.
//!
//! Tables: orders (#0 id, #1 customer, #2 amount), customers (#0 id, #1 name, #2 city),
//! staff (#0 id, #1 name, #2 boss).

use rustdb_catalog::{Column, DataType, TableSchema};
use rustdb_common::Error;
use rustdb_execution::{bind, BoundExpr, BoundSelect, BoundStatement, BoundSubquery, SubqueryKind};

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

fn filter(s: &BoundSelect) -> &BoundExpr {
    s.filter.as_ref().expect("a WHERE")
}

/// The one subquery directly in `e`.
fn only(e: &BoundExpr) -> &BoundSubquery {
    match e.subqueries().as_slice() {
        [sub] => sub,
        other => panic!("{e}: {} subqueries", other.len()),
    }
}

#[test]
fn every_form_binds() {
    // A scalar subquery, not correlated, with an aggregate of its own.
    let s = select(
        "SELECT id FROM orders WHERE amount > (SELECT MAX(amount) FROM orders WHERE customer = 2)",
    );
    assert_eq!(filter(&s).to_string(), "(#2 > $1)");
    assert!(s.grouping.is_none(), "the aggregate is the subquery's");
    let sub = only(filter(&s));
    assert_eq!(
        (sub.id, &sub.kind, sub.correlated),
        (1, &SubqueryKind::Scalar, false)
    );
    assert_eq!(filter(&sub.select).to_string(), "(#1 = 2)");
    assert!(sub.select.grouping.is_some());

    // IN with a subquery.
    let s = select("SELECT name FROM customers WHERE id IN (SELECT customer FROM orders)");
    assert_eq!(filter(&s).to_string(), "(#0 IN $1)");
    assert!(!only(filter(&s)).correlated);

    // NOT EXISTS, correlated.
    let s = select(
        "SELECT c.name FROM customers c \
         WHERE NOT EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id)",
    );
    assert_eq!(filter(&s).to_string(), "(NOT (EXISTS $1))");
    let sub = only(filter(&s));
    assert_eq!(sub.kind, SubqueryKind::Exists);
    assert!(sub.correlated);
    assert_eq!(filter(&sub.select).to_string(), "(#1 = outer #0)");

    // NOT IN, and an IN list.
    let s = select("SELECT name FROM customers WHERE id NOT IN (SELECT customer FROM orders)");
    assert_eq!(filter(&s).to_string(), "(#0 NOT IN $1)");
    let s = select("SELECT name FROM customers WHERE city NOT IN ('oslo', NULL, 'lima')");
    assert_eq!(filter(&s).to_string(), "(#2 NOT IN ('oslo', NULL, 'lima'))");
    assert!(filter(&s).subqueries().is_empty());

    // In the select list: correlated, with ORDER BY and LIMIT inside.
    let s = select(
        "SELECT c.name, (SELECT o.amount FROM orders o WHERE o.customer = c.id \
         ORDER BY o.id DESC LIMIT 1) AS latest FROM customers c",
    );
    assert_eq!(s.columns[1].name, "latest");
    assert_eq!(s.columns[1].expr.to_string(), "$1");
    assert_eq!(s.columns[1].data_type, Some(DataType::Integer));
    let sub = only(&s.columns[1].expr);
    assert!(sub.correlated);
    assert_eq!(sub.select.limit, Some(1));
    assert_eq!(sub.select.order_by.len(), 1);

    // UPDATE and DELETE: WHERE and SET.
    match bind_sql(
        "UPDATE customers SET city = (SELECT MAX(city) FROM customers) WHERE id IN \
         (SELECT customer FROM orders GROUP BY customer HAVING SUM(amount) > 1000)",
    ) {
        Ok(BoundStatement::Update {
            assignments,
            filter: Some(filter),
            ..
        }) => {
            assert_eq!(assignments[0].1.to_string(), "$1");
            assert_eq!(filter.to_string(), "(#0 IN $2)");
        }
        other => panic!("{other:?}"),
    }
    match bind_sql("DELETE FROM orders WHERE customer NOT IN (SELECT id FROM customers)") {
        Ok(BoundStatement::Delete {
            filter: Some(filter),
            ..
        }) => assert_eq!(filter.to_string(), "(#1 NOT IN $1)"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn names_inside_and_outside() {
    // Rule 2: an unqualified name is the subquery's own column, never an outer one.
    let s = select("SELECT name FROM customers WHERE id IN (SELECT id FROM orders)");
    let sub = only(filter(&s));
    assert!(!sub.correlated);
    assert_eq!(sub.select.columns[0].expr.to_string(), "#0");
    assert_eq!(
        invalid("SELECT id FROM customers WHERE EXISTS (SELECT 1 FROM orders WHERE name = 'x')"),
        "table orders has no column named name"
    );
    // Rule 1: the inner table wins when a name is used inside and outside.
    let s = select(
        "SELECT o.id FROM orders o WHERE EXISTS (SELECT 1 FROM orders o WHERE o.amount > 5)",
    );
    let sub = only(filter(&s));
    assert!(!sub.correlated);
    assert_eq!(filter(&sub.select).to_string(), "(#2 > 5)");
    // Rule 3: outer columns by table name or alias.
    let s = select(
        "SELECT id FROM customers WHERE EXISTS \
         (SELECT 1 FROM orders WHERE orders.customer = customers.id)",
    );
    assert_eq!(
        filter(&only(filter(&s)).select).to_string(),
        "(#1 = outer #0)"
    );
    // A table with an alias is known only by its alias, outside too.
    assert_eq!(
        invalid(
            "SELECT id FROM customers c WHERE EXISTS \
             (SELECT 1 FROM orders WHERE customer = customers.id)"
        ),
        "no table named customers in FROM"
    );
    assert_eq!(
        invalid("SELECT id FROM customers c WHERE EXISTS (SELECT 1 FROM orders WHERE c.nope = 1)"),
        "table c has no column named nope"
    );
    // A joined outer query: positions in its joined row.
    let s = select(
        "SELECT o.id FROM orders o JOIN customers c ON c.id = o.customer \
         WHERE EXISTS (SELECT 1 FROM staff s WHERE s.name = c.name)",
    );
    assert_eq!(
        filter(&only(filter(&s)).select).to_string(),
        "(#1 = outer #4)"
    );
}

#[test]
fn levels_and_correlation() {
    // Two levels out, and both subqueries correlated.
    let s = select(
        "SELECT c.id FROM customers c WHERE EXISTS (SELECT 1 FROM orders o \
         WHERE o.customer = c.id AND EXISTS (SELECT 1 FROM staff s WHERE s.boss = c.id))",
    );
    let outer = only(filter(&s));
    let inner = only(filter(&outer.select));
    assert_eq!((outer.id, inner.id), (1, 2), "numbered outermost first");
    assert!(outer.correlated && inner.correlated);
    assert_eq!(filter(&inner.select).to_string(), "(#2 = outer(2) #0)");

    // The middle one uses no outer column itself, but its subquery reaches past it:
    // it depends on the outer row too.
    let s = select(
        "SELECT c.id FROM customers c WHERE EXISTS (SELECT 1 FROM orders o \
         WHERE EXISTS (SELECT 1 FROM staff s WHERE s.boss = c.id))",
    );
    let outer = only(filter(&s));
    assert!(outer.correlated);
    assert!(only(filter(&outer.select)).correlated);

    // The innermost uses only the middle one's row: the middle one is not correlated.
    let s = select(
        "SELECT c.id FROM customers c WHERE EXISTS (SELECT 1 FROM orders o \
         WHERE EXISTS (SELECT 1 FROM staff s WHERE s.boss = o.customer))",
    );
    let outer = only(filter(&s));
    let inner = only(filter(&outer.select));
    assert!(!outer.correlated);
    assert!(inner.correlated);
    assert_eq!(filter(&inner.select).to_string(), "(#2 = outer #1)");

    // Side by side: each is judged on its own.
    let s = select(
        "SELECT c.id FROM customers c WHERE EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id) \
         OR EXISTS (SELECT 1 FROM staff) OR c.id IN (SELECT boss FROM staff s WHERE s.id = c.id)",
    );
    let subs = filter(&s).subqueries();
    assert_eq!(
        subs.iter()
            .map(|s| (s.id, s.correlated))
            .collect::<Vec<_>>(),
        [(1, true), (2, false), (3, true)]
    );
}

#[test]
fn shapes_and_types() {
    assert_eq!(
        invalid("SELECT id FROM customers WHERE id = (SELECT id, customer FROM orders)"),
        "a subquery used as a value must select one column, this one selects 2"
    );
    assert_eq!(
        invalid("SELECT id FROM customers WHERE id = (SELECT * FROM orders)"),
        "a subquery used as a value must select one column, this one selects 3"
    );
    assert_eq!(
        invalid("SELECT id FROM customers WHERE id IN (SELECT * FROM orders)"),
        "a subquery after IN must select one column, this one selects 3"
    );
    // EXISTS takes any SELECT; it is BOOLEAN.
    let s = select("SELECT EXISTS (SELECT * FROM orders) AS any FROM customers");
    assert_eq!(s.columns[0].data_type, Some(DataType::Boolean));
    // A scalar subquery has its column's type, and none when that is always NULL.
    let s =
        select("SELECT (SELECT name FROM customers LIMIT 1), (SELECT NULL FROM orders) FROM staff");
    assert_eq!(s.columns[0].data_type, Some(DataType::Text));
    assert_eq!(s.columns[1].data_type, None);
    select("SELECT id FROM orders WHERE id = (SELECT NULL FROM orders)");

    let message = invalid("SELECT id FROM customers WHERE name = (SELECT id FROM orders)");
    assert!(
        message.contains("cannot compare TEXT with INTEGER"),
        "{message}"
    );
    assert_eq!(
        invalid("SELECT id FROM customers WHERE name IN (SELECT id FROM orders)"),
        "type error: cannot compare TEXT with INTEGER: name is TEXT, and the subquery selects \
         INTEGER, in name IN (SELECT id FROM orders)"
    );
    assert_eq!(
        invalid("SELECT id FROM customers WHERE id IN (1, 'a')"),
        "type error: IN compares id with values of one type, but 'a' is TEXT, not INTEGER, in \
         id IN (1, 'a')"
    );
    // NULL fits any type, but the values still need one type between them.
    select("SELECT id FROM customers WHERE id IN (NULL, 2)");
    select("SELECT id FROM customers WHERE NULL IN (1, 2)");
    assert!(invalid("SELECT id FROM customers WHERE NULL IN (1, 'a')")
        .contains("but 'a' is TEXT, not INTEGER"));
    let message = invalid("SELECT id FROM customers WHERE (SELECT city FROM customers LIMIT 1)");
    assert!(message.contains("WHERE needs a BOOLEAN"), "{message}");
    assert_eq!(
        invalid("UPDATE customers SET name = (SELECT id FROM orders)"),
        "type error: column customers.name is TEXT, but (SELECT id FROM orders) is INTEGER"
    );
}

#[test]
fn where_subqueries_may_appear() {
    for (sql, place) in [
        (
            "SELECT * FROM orders o JOIN customers c ON c.id IN (SELECT customer FROM orders)",
            "ON",
        ),
        (
            "SELECT SUM((SELECT 1 FROM orders)) FROM customers",
            "an aggregate's argument",
        ),
        (
            "SELECT COUNT(EXISTS (SELECT 1 FROM orders)) FROM customers",
            "an aggregate's argument",
        ),
    ] {
        assert_eq!(
            invalid(sql),
            format!("subqueries are not allowed in {place}"),
            "{sql}"
        );
    }
    assert_eq!(
        invalid("INSERT INTO orders VALUES ((SELECT 1 FROM orders), 1, 1)"),
        "subqueries are not allowed in VALUES (INSERT ... SELECT copies rows from a query)"
    );
    // Allowed: WHERE, HAVING, the select list, inside another subquery; IN lists in ON;
    // outer columns in a subquery's own ON.
    for sql in [
        "SELECT customer FROM orders GROUP BY customer \
         HAVING SUM(amount) > (SELECT MAX(amount) FROM orders)",
        "SELECT (SELECT (SELECT 1 FROM staff) FROM orders LIMIT 1) FROM customers",
        "SELECT * FROM orders o JOIN customers c ON c.id IN (1, 2)",
        "SELECT c.id FROM customers c WHERE EXISTS \
         (SELECT 1 FROM orders o JOIN staff s ON s.id = c.id)",
        "UPDATE orders SET amount = 0 WHERE NOT EXISTS \
         (SELECT 1 FROM customers c WHERE c.id = orders.customer)",
    ] {
        select_or_statement(sql);
    }
}

fn select_or_statement(sql: &str) {
    if let Err(e) = bind_sql(sql) {
        panic!("{sql}: {e}");
    }
}

#[test]
fn grouped_queries_around_a_subquery() {
    // Rule 7: in the select list or HAVING of a grouped query, an outer column must be
    // a GROUP BY column; it is read from the group row.
    let s = select(
        "SELECT o.customer, (SELECT c.name FROM customers c WHERE c.id = o.customer) \
         FROM orders o GROUP BY o.customer",
    );
    assert_eq!(
        filter(&only(&s.columns[1].expr).select).to_string(),
        "(#0 = outer #0)"
    );
    let s = select(
        "SELECT o.amount, o.customer FROM orders o GROUP BY o.amount, o.customer \
         HAVING EXISTS (SELECT 1 FROM customers c WHERE c.id = o.customer)",
    );
    let having = s.grouping.as_ref().unwrap().having.as_ref().unwrap();
    assert_eq!(filter(&only(having).select).to_string(), "(#0 = outer #1)");
    assert_eq!(
        invalid(
            "SELECT o.customer FROM orders o GROUP BY o.customer \
             HAVING EXISTS (SELECT 1 FROM customers c WHERE c.id = o.amount)"
        ),
        "column o.amount is not a GROUP BY column of the grouped query around this subquery, \
         so the subquery cannot use it"
    );
    // WHERE of a grouped query reads table rows, so any column will do there.
    let s = select(
        "SELECT o.customer FROM orders o \
         WHERE EXISTS (SELECT 1 FROM customers c WHERE c.id = o.amount) GROUP BY o.customer",
    );
    assert_eq!(
        filter(&only(filter(&s)).select).to_string(),
        "(#0 = outer #2)"
    );
}
