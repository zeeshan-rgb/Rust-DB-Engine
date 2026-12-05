//! Creates a small database through the Phase 3 API.
//!
//! cargo run -p rustdb-catalog --example company -- company.rdb
//! cargo run -p rustdb-cli -- tables company.rdb

use rustdb_catalog::{Column, DataType, Database, Value};

fn main() -> rustdb_common::Result<()> {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "company.rdb".to_string());
    let mut db = Database::create(&path)?;

    db.create_table(
        "users",
        vec![
            Column::new("id", DataType::Integer).primary_key(),
            Column::new("name", DataType::Text).not_null(),
            Column::new("active", DataType::Boolean),
        ],
    )?;
    db.create_table(
        "orders",
        vec![
            Column::new("id", DataType::Integer).primary_key(),
            Column::new("user_id", DataType::Integer).not_null(),
            Column::new("note", DataType::Text),
        ],
    )?;

    let ada = db.insert("users", vec![1.into(), "Ada".into(), true.into()])?;
    db.insert("users", vec![2.into(), "Grace".into(), Value::Null])?;
    db.insert("orders", vec![10.into(), 1.into(), "first order".into()])?;
    println!("inserted Ada at row id {ada}");

    let mut scan = db.scan("users")?;
    while let Some((rid, row)) = scan.next(&mut db)? {
        let row: Vec<String> = row.iter().map(|v| v.to_string()).collect();
        println!("users {rid}: {}", row.join(", "));
    }
    db.close()
}
