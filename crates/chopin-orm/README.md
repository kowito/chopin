# chopin-orm

[![Build status](https://github.com/kowito/chopin/actions/workflows/CI.yml/badge.svg?branch=main)](https://github.com/kowito/chopin/actions/workflows/CI.yml)
[![Crates.io](https://img.shields.io/crates/v/chopin-orm)](https://crates.io/crates/chopin-orm)
[![Downloads](https://img.shields.io/crates/d/chopin-orm.svg)](https://crates.io/crates/chopin-orm)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/kowito/chopin/blob/main/LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.75+-blue.svg)](https://www.rust-lang.org)

> **High-fidelity engineering for the modern virtuoso.**

`chopin-orm` is a high‑performance, type‑safe ORM built on top of `chopin-pg`. It provides derive-macro-driven model mapping, a fluent query DSL with type-safe column expressions, relationships, auto-migration, pagination, and ActiveModel partial updates.

## Features

- **Derive macro** — `#[derive(Model)]` generates `FromRow`, column enum, and full CRUD methods
- **Type-safe column DSL** — `UserColumn::name.eq("Alice")` instead of raw strings
- **Quoted identifiers** — every generated table/column name is double-quoted, so reserved words (`order`, `user`, `group`) and raw identifiers (`r#type`) just work
- **Relationships** — `has_many` / `belongs_to` with lazy loading and JOIN support
- **Auto-migration** — `sync_schema()` diffs and migrates table columns automatically
- **Pagination** — `.paginate(page_size).page(n).fetch()` returns `Page<M>` with total counts
- **Safe ordering** — `.order_by_col(UserColumn::name, Order::Asc)` and the whitelisted `.order_by_column("name", order)?` for user-supplied sort keys
- **ActiveModel** — partial updates tracking only changed fields
- **Validation** — `Validate` trait with default pass-through; implement custom rules
- **Upsert** — INSERT ... ON CONFLICT UPDATE for idempotent writes
- **Aggregations** — `.count()`, `ColumnTrait::sum()`, `.max()`, `.min()` with GROUP BY / HAVING
- **Mock executor** — `MockExecutor` + `mock_row!` for unit testing without a database
- **Logged executor** — `LoggedExecutor` wraps any executor for SQL tracing
- **Migration system** — `MigrationManager` with `up`/`down`/`down_steps`: one transaction per migration, advisory-locked against concurrent runs

## 🛠️ Quick Start

```rust
use chopin_orm::{Model, PgPool, Validate, builder::ColumnTrait};
use chopin_pg::PgConfig;

#[derive(Model, Debug, Clone)]
#[model(table_name = "users")]
struct User {
    #[model(primary_key)]
    id: i32,
    name: String,
    email: String,
    age: Option<i32>,
}

impl Validate for User {
    fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if self.email.is_empty() {
            errors.push("Email cannot be empty".to_string());
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = PgConfig::from_url("postgres://user:pass@localhost:5432/db")?;
    let mut pool = PgPool::connect(config, 5)?;

    // Auto-migrate table schema
    User::sync_schema(&mut pool)?;

    // Insert (id auto-populated from RETURNING)
    let mut user = User { id: 0, name: "Alice".into(), email: "alice@example.com".into(), age: Some(30) };
    user.insert(&mut pool)?;
    println!("Inserted user id: {}", user.id);

    // Type-safe query with column DSL
    use UserColumn::*;
    let users = User::find()
        .filter(name.eq("Alice"))
        .filter(age.gt(25))
        .all(&mut pool)?;

    // Partial update (only specified columns)
    let mut u = users[0].clone();
    u.name = "Alice Updated".into();
    u.update_columns(&mut pool, &["name"])?;

    // Count
    let count = User::find().count(&mut pool)?;
    println!("Total users: {}", count);

    // Delete
    u.delete(&mut pool)?;

    Ok(())
}
```

## 🔗 Relationships

```rust
#[derive(Model, Debug, Clone)]
#[model(table_name = "users", has_many(Post, fk = "user_id"))]
struct User {
    #[model(primary_key)]
    id: i32,
    name: String,
}

#[derive(Model, Debug, Clone)]
#[model(table_name = "posts")]
struct Post {
    #[model(primary_key)]
    id: i32,
    title: String,
    #[model(belongs_to(User))]
    user_id: i32,
}

impl Validate for User {}
impl Validate for Post {}

// Lazy loading
let posts = user.fetch_posts(&mut pool)?;        // has_many
let author = post.fetch_user(&mut pool)?;         // belongs_to (field `user_id` → `fetch_user`)

// JOIN queries (the select list is qualified with the model's table, and the
// foreign key references the parent's actual primary key column)
let users_with_posts = User::find()
    .join_child::<Post>()
    .all(&mut pool)?;
```

## 📦 ActiveModel (Partial Updates)

```rust
use chopin_orm::ActiveModel;

let user = User::find().filter(UserColumn::id.eq(1)).one(&mut pool)?.unwrap();
let mut active = ActiveModel::from_model(user);
active.set("name", "New Name");
active.save(&mut pool)?;  // UPDATE "users" SET "name" = $1 WHERE "id" = $2 RETURNING ...
```

## 📄 Pagination

```rust
let page = User::find()
    .filter(UserColumn::age.gt(18))
    .order_by_col(UserColumn::name, Order::Asc)
    .paginate(20)        // 20 items per page (0 is rejected with an error)
    .page(1)             // 1-indexed; page 0 is treated as page 1
    .fetch(&mut pool)?;

println!("Page {}/{}, {} items", page.page, page.total_pages, page.items.len());
```

The total comes from `SELECT COUNT(*) FROM (<query>) AS t`: filters, joins,
`GROUP BY` and `HAVING` are respected while `ORDER BY`, `LIMIT` and `OFFSET`
are ignored (the same holds for `QueryBuilder::count`).

## 🧪 Testing with MockExecutor

```rust
use chopin_orm::MockExecutor;
use chopin_pg::Row;

let mut mock = MockExecutor::new();
mock.push_result(vec![
    mock_row!("id" => 1, "name" => "Alice", "email" => "a@b.com", "age" => 30),
]);

let users = User::find().all(&mut mock)?;
assert_eq!(users.len(), 1);
assert_eq!(mock.executed_queries[0].0, r#"SELECT "id", "name", "email", "age" FROM "users""#);
assert!(mock.executed_params[0].is_empty()); // bound values are recorded too
```

Every statement passed to `MockExecutor` is checked: its `$n` placeholders must be
exactly `$1..$n` for the parameters supplied, otherwise the call returns an error.

## 🏷️ Identifiers, keys and column types

- **Quoting.** Table and column names are emitted as quoted identifiers
  (`"user"."order"`). Quoted names are **case-sensitive** in PostgreSQL:
  `#[model(table_name = "Users")]` now refers to a table literally named
  `Users`, not `users`. Default table names stay lowercase (`User` → `users`).
  A `.` in `table_name` separates the schema (`"app.users"` → `"app"."users"`).
- **Raw identifiers.** `pub r#type: String` maps to the column `type`.
- **Primary keys.** A single integer primary key is database-generated
  (`SERIAL`/`BIGSERIAL`) unless you write
  `#[model(primary_key, generated = false)]` for a natural key. Composite keys
  (`#[model(primary_key)]` on several fields) are never generated.
- **Upsert.** If a generated primary key still holds `0`, `upsert()` inserts a
  new row and lets the database assign the key; otherwise it runs
  `INSERT … ON CONFLICT (pk) DO UPDATE`. Generated non-key columns are never
  written. Upserting an explicit key that does not exist inserts it without
  advancing the sequence.
- **Types.** `i16`, `i32`, `i64`, `f32`, `f64`, `bool`, `String`, `Vec<u8>`
  (`BYTEA`), `Vec<i16|i32|i64|f32|f64|bool|String>` (arrays), `NaiveDateTime`
  (feature `chrono`), `Decimal` (feature `decimal`), `IpAddr`, and `Option<T>`
  of these. Any other type is a compile error unless the field has
  `#[model(sql_type = "...")]` and the type implements `ToSql` +
  `ExtractValue`. Unknown or malformed `#[model(...)]` attributes are compile
  errors too.

## 🛡️ Raw SQL vs. typed methods

`Condition::new(...)`, `order_by(&str)`, `group_by(&str)` and `join(&str)`
insert their text **verbatim** — never build them from user input. Use the typed
methods instead:

```rust
use chopin_orm::builder::{ColumnTrait, Order};

// ?sort=name&dir=desc — the column name is checked against the model
let order: Order = params.dir.parse()?;
let users = User::find()
    .filter(UserColumn::name.contains(&params.q)) // LIKE '%…%' with % and _ escaped
    .order_by_column(&params.sort, order)?
    .group_by_col(UserColumn::age)
    .all(&mut pool)?;

// manual patterns: chopin_orm::escape_like(user_input)
```

In raw conditions, values are always bind parameters: write `{}` per value, or
`$1..$n` to refer to the condition's own values. The builder renumbers them
across conditions and never touches text inside string literals.
`is_in(vec![])` yields `FALSE` and `not_in(vec![])` yields `TRUE`.

## 🚚 Migrations

```rust
use chopin_orm::migrations::{Migration, MigrationManager};

MigrationManager::up(&mut pool, &migrations)?;            // apply pending
MigrationManager::down_steps(&mut pool, &migrations, 1)?; // revert the last one
MigrationManager::down(&mut pool, &migrations)?;          // revert all
```

Each migration runs in a transaction together with its `__chopin_migrations`
ledger row (a savepoint when the executor is already in a transaction), and the
whole run holds a PostgreSQL advisory lock, so concurrently starting instances
apply each migration once. Return `false` from `Migration::transactional()` for
statements such as `CREATE INDEX CONCURRENTLY`.
