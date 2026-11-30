use chopin_orm::Model;
use chopin_orm::builder::ColumnTrait;
use chopin_pg::types::ToParam;
use chopin_pg::{PgConfig, PgPool};

/// Connection settings for the test database, from `PG_HOST`, `PG_PORT`,
/// `PG_USER`, `PG_PASSWORD`, `PG_DATABASE` (as set in CI); defaults to a local
/// `chopin:chopin@localhost:5432/postgres` server.
fn test_config() -> PgConfig {
    let var = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let port = var("PG_PORT", "5432")
        .parse()
        .expect("PG_PORT must be a port number");
    PgConfig::new(
        &var("PG_HOST", "localhost"),
        port,
        &var("PG_USER", "chopin"),
        &var("PG_PASSWORD", "chopin"),
        &var("PG_DATABASE", "postgres"),
    )
}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_users")]
pub struct User {
    #[model(primary_key)]
    pub id: i32,
    pub name: String,
    pub age: i32,
    pub is_active: bool,
}
impl chopin_orm::Validate for User {}

#[test]
fn test_orm_crud() {
    let config = test_config();
    let mut pool = PgPool::connect(config, 1).unwrap();

    {
        let mut conn = pool.get().unwrap();
        // Setup table
        conn.execute(
            "CREATE TABLE IF NOT EXISTS orm_users (
                id SERIAL PRIMARY KEY,
                name TEXT NOT NULL,
                age INT NOT NULL,
                is_active BOOLEAN NOT NULL
            )",
            &[],
        )
        .unwrap();
        conn.execute("TRUNCATE TABLE orm_users RESTART IDENTITY", &[])
            .unwrap();
    }

    // Test Insert
    let mut user = User {
        id: 0,
        name: "Alice".to_string(),
        age: 30,
        is_active: true,
    };
    user.insert(&mut pool).unwrap();
    assert!(user.id > 0);

    // Test Find One using DSL!
    let found = User::find()
        .filter(UserColumn::name.eq("Alice".to_param()))
        .one(&mut pool)
        .unwrap()
        .expect("User should exist");

    assert_eq!(found.name, "Alice");
    assert_eq!(found.age, 30);

    // Test Update
    user.age = 31;
    user.update(&mut pool).unwrap();

    let updated = User::find()
        .filter(UserColumn::id.eq(user.id.to_param()))
        .one(&mut pool)
        .unwrap()
        .unwrap();
    assert_eq!(updated.age, 31);

    // Test Find All
    let mut user2 = User {
        id: 0,
        name: "Bob".to_string(),
        age: 25,
        is_active: false,
    };
    user2.insert(&mut pool).unwrap();

    let all_users = User::find().order_by("id ASC").all(&mut pool).unwrap();
    assert_eq!(all_users.len(), 2);
    assert_eq!(all_users[0].name, "Alice");
    assert_eq!(all_users[1].name, "Bob");

    // Test Delete
    user.delete(&mut pool).unwrap();
    let all_users_after_delete = User::find().all(&mut pool).unwrap();
    assert_eq!(all_users_after_delete.len(), 1);
    assert_eq!(all_users_after_delete[0].name, "Bob");
}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_all_types")]
pub struct AllTypesModel {
    #[model(primary_key)]
    pub id: i64,
    pub name: String,
    pub age: i32,
    pub is_active: bool,
    pub score: f64,
    pub optional_text: Option<String>,
    pub optional_int: Option<i32>,
}
impl chopin_orm::Validate for AllTypesModel {}

#[test]
fn test_exhaustive_types() {
    let config = test_config();
    let mut pool = PgPool::connect(config, 1).unwrap();

    {
        let mut conn = pool.get().unwrap();
        conn.execute(
            "CREATE TABLE IF NOT EXISTS orm_all_types (
                id BIGSERIAL PRIMARY KEY,
                name TEXT NOT NULL,
                age INT NOT NULL,
                is_active BOOLEAN NOT NULL,
                score DOUBLE PRECISION NOT NULL,
                optional_text TEXT,
                optional_int INT
            )",
            &[],
        )
        .unwrap();
        conn.execute("TRUNCATE TABLE orm_all_types RESTART IDENTITY", &[])
            .unwrap();
    }

    // Insert fully populated model
    let mut full_model = AllTypesModel {
        id: 0,
        name: "Full".to_string(),
        age: 42,
        is_active: true,
        score: 99.9,
        optional_text: Some("hello".to_string()),
        optional_int: Some(84),
    };
    full_model.insert(&mut pool).unwrap();

    // Insert model with Nulls
    let mut null_model = AllTypesModel {
        id: 0,
        name: "Nulls".to_string(),
        age: 0,
        is_active: false,
        score: 0.0,
        optional_text: None,
        optional_int: None,
    };
    null_model.insert(&mut pool).unwrap();

    let all = AllTypesModel::find()
        .order_by("id ASC")
        .all(&mut pool)
        .unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].optional_text, Some("hello".to_string()));
    assert_eq!(all[0].optional_int, Some(84));
    assert_eq!(all[1].optional_text, None);
    assert_eq!(all[1].optional_int, None);

    // Filter by Option wrapper None / Null mapping natively
    let found = AllTypesModel::find()
        .filter(AllTypesModelColumn::optional_text.is_null())
        .all(&mut pool)
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name, "Nulls");
}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_tx")]
pub struct TxModel {
    #[model(primary_key)]
    pub id: i32,
    pub name: String,
}
impl chopin_orm::Validate for TxModel {}

#[test]
fn test_transactions() {
    let config = test_config();
    let mut pool = PgPool::connect(config, 1).unwrap();

    {
        let mut conn = pool.get().unwrap();
        conn.execute(
            "CREATE TABLE IF NOT EXISTS orm_tx (
                id SERIAL PRIMARY KEY,
                name TEXT NOT NULL
            )",
            &[],
        )
        .unwrap();
        conn.execute("TRUNCATE TABLE orm_tx RESTART IDENTITY", &[])
            .unwrap();
    }

    // 1. Commit Test
    {
        let mut pg_conn = pool.get().unwrap();
        let mut tx = chopin_orm::Transaction::begin(&mut pg_conn).unwrap();
        let mut model1 = TxModel {
            id: 0,
            name: "Commit Me".to_string(),
        };
        model1.insert(&mut tx).unwrap();
        tx.commit().unwrap();
    }

    let found_commit = TxModel::find().all(&mut pool).unwrap();
    assert_eq!(found_commit.len(), 1);

    // 2. Rollback Test
    {
        let mut pg_conn2 = pool.get().unwrap();
        let mut tx2 = chopin_orm::Transaction::begin(&mut pg_conn2).unwrap();
        let mut model2 = TxModel {
            id: 0,
            name: "Rollback Me".to_string(),
        };
        model2.insert(&mut tx2).unwrap();

        // verify it's inside the transaction
        let found_in_tx = TxModel::find().all(&mut tx2).unwrap();
        assert_eq!(found_in_tx.len(), 2);

        tx2.rollback().unwrap();
    }

    // Verify it is gone
    let final_found = TxModel::find().all(&mut pool).unwrap();
    assert_eq!(final_found.len(), 1);
    assert_eq!(final_found[0].name, "Commit Me");
}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_adv")]
pub struct AdvModel {
    #[model(primary_key)]
    pub id: i32,
    pub name: String,
    pub hits: i32,
}
impl chopin_orm::Validate for AdvModel {}

#[test]
fn test_advanced_queries() {
    let config = test_config();
    let mut pool = PgPool::connect(config, 1).unwrap();

    {
        let mut conn = pool.get().unwrap();
        conn.execute(
            "CREATE TABLE IF NOT EXISTS orm_adv (
                id SERIAL PRIMARY KEY,
                name TEXT NOT NULL,
                hits INT NOT NULL
            )",
            &[],
        )
        .unwrap();
        conn.execute("TRUNCATE TABLE orm_adv RESTART IDENTITY", &[])
            .unwrap();
    }

    // 1. Test Count
    let mut m1 = AdvModel {
        id: 0,
        name: "A".to_string(),
        hits: 10,
    };
    let mut m2 = AdvModel {
        id: 0,
        name: "B".to_string(),
        hits: 20,
    };
    m1.insert(&mut pool).unwrap();
    m2.insert(&mut pool).unwrap();

    let total = AdvModel::find().count(&mut pool).unwrap();
    assert_eq!(total, 2);

    let filtered_count = AdvModel::find()
        .filter(AdvModelColumn::hits.gt(15.to_param()))
        .count(&mut pool)
        .unwrap();
    assert_eq!(filtered_count, 1);

    // 2. Test Upsert
    // m1 currently has hits: 10. We will try to 'insert' a new record but force the same ID.
    let mut upsert_model = AdvModel {
        id: m1.id,
        name: "A_Updated".to_string(),
        hits: 99,
    };

    // This would normally fail with unique constraint violation on `id`.
    // However, `upsert` handles it and updates the row.
    upsert_model.upsert(&mut pool).unwrap();

    let total_after_upsert = AdvModel::find().count(&mut pool).unwrap();
    assert_eq!(total_after_upsert, 2); // Still 2 rows!

    let updated_a = AdvModel::find()
        .filter(AdvModelColumn::id.eq(m1.id.to_param()))
        .one(&mut pool)
        .unwrap()
        .unwrap();
    assert_eq!(updated_a.name, "A_Updated");
    assert_eq!(updated_a.hits, 99);
}

#[test]
fn test_active_model_partial_update() {
    let config = test_config();
    let mut pool = PgPool::connect(config, 1).unwrap();

    {
        let mut conn = pool.get().unwrap();
        conn.execute(
            "CREATE TABLE IF NOT EXISTS orm_active_test (
                id SERIAL PRIMARY KEY,
                name TEXT NOT NULL,
                age INT NOT NULL
            )",
            &[],
        )
        .unwrap();
        conn.execute("TRUNCATE TABLE orm_active_test RESTART IDENTITY", &[])
            .unwrap();
    }

    #[derive(Model, Debug, Clone, PartialEq)]
    #[model(table_name = "orm_active_test")]
    pub struct ActiveTest {
        #[model(primary_key)]
        pub id: i32,
        pub name: String,
        pub age: i32,
    }
    impl chopin_orm::Validate for ActiveTest {}

    use chopin_orm::active_model::ActiveModel;

    // 1. Insert initial record
    let mut model = ActiveTest {
        id: 0,
        name: "Initial".to_string(),
        age: 20,
    };
    model.insert(&mut pool).unwrap();

    // 2. Convert to ActiveModel and perform partial update
    let mut active_model: ActiveModel<ActiveTest> = model.clone().into();

    // Only set 'age'
    active_model.set("age", 25);

    active_model.update(&mut pool).unwrap();
    let updated_model = active_model.inner;

    // Verify 'age' was updated but 'name' stayed the same
    assert_eq!(updated_model.age, 25);
    assert_eq!(updated_model.name, "Initial");

    // 3. Test with another partial update
    let mut active_model2: ActiveModel<ActiveTest> = updated_model.into();
    active_model2.set("name", "Updated Name".to_string());

    active_model2.update(&mut pool).unwrap();
    let final_model = active_model2.inner;
    assert_eq!(final_model.name, "Updated Name");
    assert_eq!(final_model.age, 25);
}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_introspection_test")]
pub struct IntrospectionTest {
    #[model(primary_key)]
    pub id: i32,
    pub title: String,
    pub body: Option<String>,
}
impl chopin_orm::Validate for IntrospectionTest {}

#[test]
fn test_schema_introspection() {
    let config = test_config();
    let mut pool = PgPool::connect(config, 1).unwrap();

    let stmt = IntrospectionTest::create_table_stmt();
    println!("Generated CREATE TABLE stmt:\n{}", stmt);

    assert!(stmt.contains(r#"CREATE TABLE IF NOT EXISTS "orm_introspection_test""#));
    assert!(stmt.contains(r#""id" SERIAL PRIMARY KEY"#));
    assert!(stmt.contains(r#""title" TEXT NOT NULL"#));
    assert!(stmt.contains(r#""body" TEXT"#) && !stmt.contains(r#""body" TEXT NOT NULL"#)); // Optional, so no NOT NULL

    {
        let mut conn = pool.get().unwrap();
        // Drop it first to ensure clean state
        conn.execute("DROP TABLE IF EXISTS orm_introspection_test", &[])
            .unwrap();
    }

    // Now create it natively using the ORM's trait method
    IntrospectionTest::create_table(&mut pool).unwrap();

    // Verify we can insert into it
    let mut model = IntrospectionTest {
        id: 0, // Should be generated
        title: "Hello Introspection".to_string(),
        body: None,
    };
    model.insert(&mut pool).unwrap();
    assert!(model.id > 0);

    let found = IntrospectionTest::find().one(&mut pool).unwrap().unwrap();
    assert_eq!(found.title, "Hello Introspection");
}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_agg_test")]
pub struct AggTest {
    #[model(primary_key)]
    pub id: i32,
    pub group_id: i32,
    pub score: i32,
}
impl chopin_orm::Validate for AggTest {}

#[test]
fn test_aggregations() {
    let config = test_config();
    let mut pool = PgPool::connect(config, 1).unwrap();

    {
        let mut conn = pool.get().unwrap();
        conn.execute("DROP TABLE IF EXISTS orm_agg_test", &[])
            .unwrap();
    }
    AggTest::create_table(&mut pool).unwrap();

    // Insert data
    let data = vec![
        (1, 10),
        (1, 20),
        (1, 30), // Group 1, sum: 60, count: 3, max: 30
        (2, 5),
        (2, 5),   // Group 2, sum: 10, count: 2, max: 5
        (3, 100), // Group 3, sum: 100, count: 1, max: 100
    ];

    for (g, s) in data {
        AggTest {
            id: 0,
            group_id: g,
            score: s,
        }
        .insert(&mut pool)
        .unwrap();
    }

    // Test specific aggregation: SELECT group_id, SUM(score) FROM table GROUP BY group_id HAVING SUM(score) > 50 ORDER BY group_id ASC
    let raw_rows = AggTest::find()
        .select_only(vec![
            chopin_orm::builder::Expr::new("group_id", vec![]),
            AggTestColumn::score.sum(),
        ])
        .group_by("group_id")
        .having(chopin_orm::builder::Expr::new(
            "SUM(score) > {}",
            vec![50i64.to_param()],
        ))
        .order_by("group_id ASC")
        .into_raw(&mut pool)
        .unwrap();

    // Expecting Group 1 (sum 60) and Group 3 (sum 100)
    assert_eq!(raw_rows.len(), 2);

    let g1 = if let chopin_pg::PgValue::Int4(v) = raw_rows[0].get(0).unwrap() {
        v
    } else {
        panic!("Wrong type")
    };
    let s1 = if let chopin_pg::PgValue::Int8(v) = raw_rows[0].get(1).unwrap() {
        v
    } else {
        panic!("Wrong type")
    };
    assert_eq!(g1, 1);
    assert_eq!(s1, 60);

    let g3 = if let chopin_pg::PgValue::Int4(v) = raw_rows[1].get(0).unwrap() {
        v
    } else {
        panic!("Wrong type")
    };
    let s3 = if let chopin_pg::PgValue::Int8(v) = raw_rows[1].get(1).unwrap() {
        v
    } else {
        panic!("Wrong type")
    };
    assert_eq!(g3, 3);
    assert_eq!(s3, 100);
}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_authors")]
#[model(has_many(RelPost, fk = "author_id"))]
pub struct Author {
    #[model(primary_key)]
    pub id: i32,
    pub name: String,
}
impl chopin_orm::Validate for Author {}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_posts")]
pub struct RelPost {
    #[model(primary_key)]
    pub id: i32,
    pub title: String,
    #[model(belongs_to(Author))]
    pub author_id: i32,
}
impl chopin_orm::Validate for RelPost {}

#[test]
fn test_relationships() {
    let config = test_config();
    let mut pool = PgPool::connect(config, 1).unwrap();

    {
        let mut conn = pool.get().unwrap();
        conn.execute("DROP TABLE IF EXISTS orm_posts", &[]).unwrap();
        conn.execute("DROP TABLE IF EXISTS orm_authors", &[])
            .unwrap();
    }

    let author_stmt = Author::create_table_stmt();
    let post_stmt = RelPost::create_table_stmt();
    println!("Author STMT:\n{}", author_stmt);
    println!("Post STMT:\n{}", post_stmt);

    assert!(post_stmt.contains(r#"FOREIGN KEY ("author_id") REFERENCES "orm_authors" ("id")"#));

    Author::create_table(&mut pool).unwrap();
    RelPost::create_table(&mut pool).unwrap();

    let mut a1 = Author {
        id: 0,
        name: "Alice".to_string(),
    };
    a1.insert(&mut pool).unwrap();

    let mut p1 = RelPost {
        id: 0,
        title: "Alice First Post".to_string(),
        author_id: a1.id,
    };
    p1.insert(&mut pool).unwrap();

    // Custom JOIN Test
    let raw = RelPost::find()
        .join("JOIN orm_authors ON orm_authors.id = orm_posts.author_id")
        .select_only(vec![
            chopin_orm::builder::Expr::new("orm_posts.title", vec![]),
            chopin_orm::builder::Expr::new("orm_authors.name", vec![]),
        ])
        .into_raw(&mut pool)
        .unwrap();

    assert_eq!(raw.len(), 1);

    let post_title = if let chopin_pg::PgValue::Text(ref s) = raw[0].get(0).unwrap() {
        s.clone()
    } else {
        panic!()
    };
    let author_name = if let chopin_pg::PgValue::Text(ref s) = raw[0].get(1).unwrap() {
        s.clone()
    } else {
        panic!()
    };

    assert_eq!(post_title, "Alice First Post");
    assert_eq!(author_name, "Alice");

    // Lazy Loading test
    let loaded_author = p1.fetch_author(&mut pool).unwrap().unwrap();
    assert_eq!(loaded_author.id, a1.id);
    assert_eq!(loaded_author.name, "Alice");

    let loaded_posts = a1.fetch_relposts(&mut pool).unwrap();
    assert_eq!(loaded_posts.len(), 1);
    assert_eq!(loaded_posts[0].title, "Alice First Post");
}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_automigrate_test")]
pub struct AutoMigrateV1 {
    #[model(primary_key)]
    pub id: i32,
    pub name: String,
}
impl chopin_orm::Validate for AutoMigrateV1 {}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_automigrate_test")]
pub struct AutoMigrateV2 {
    #[model(primary_key)]
    pub id: i32,
    pub name: String,
    pub age: Option<i32>,
}
impl chopin_orm::Validate for AutoMigrateV2 {}

#[test]
fn test_auto_migrate_and_partial_updates() {
    let config = test_config();
    let mut pool = PgPool::connect(config, 1).unwrap();

    {
        let mut conn = pool.get().unwrap();
        conn.execute("DROP TABLE IF EXISTS orm_automigrate_test", &[])
            .unwrap();
    }

    // Step 1: Create V1 table
    AutoMigrateV1::sync_schema(&mut pool).unwrap();

    // Insert V1 data
    let mut item1 = AutoMigrateV1 {
        id: 0,
        name: "V1 Item".to_string(),
    };
    item1.insert(&mut pool).unwrap();

    // Step 2: Auto Migrate to V2 (adds 'age' column)
    AutoMigrateV2::sync_schema(&mut pool).unwrap();

    // Verify V2 can fetch V1 record
    let found_v2 = AutoMigrateV2::find().one(&mut pool).unwrap().unwrap();
    assert_eq!(found_v2.name, "V1 Item");
    assert_eq!(found_v2.age, None);

    // Step 3: Test partial update (update_columns)
    let mut item_to_update = found_v2.clone();
    item_to_update.age = Some(42);
    item_to_update.name = "Updated Name".to_string();

    // Only update 'age', name should remain unchanged in DB if we were using a raw query,
    // but update_columns uses the current values in the struct.
    // Wait, update_columns takes a list of columns to update.
    let updated = item_to_update.update_columns(&mut pool, &["age"]).unwrap();

    assert_eq!(updated.age, Some(42));
    assert_eq!(updated.name, "V1 Item"); // Struct had "Updated Name", but we only pushed "age" literal to DB. 
    // Wait, our update_columns implementation takes values from the struct.
    // So if item_to_update.name was "Updated Name", but we only updated "age",
    // the DB still has "V1 Item". The returned struct from `update_columns` should reflect the DB state.

    let final_check = AutoMigrateV2::find().one(&mut pool).unwrap().unwrap();
    assert_eq!(final_check.age, Some(42));
    assert_eq!(final_check.name, "V1 Item");
}

// ═══════════════════════════════════════════════════════════════════════════
// Regression tests: identifier quoting, placeholders, pagination, primary
// keys, joins, migrations.
// ═══════════════════════════════════════════════════════════════════════════

use chopin_orm::builder::Order;
use chopin_orm::migrations::{Migration, MigrationManager};
use chopin_orm::{Executor, OrmResult, ToSql};

fn exec(pool: &mut PgPool, sql: &str) {
    pool.get()
        .unwrap()
        .execute(sql, &[])
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "user")]
pub struct ReservedItem {
    #[model(primary_key)]
    pub id: i32,
    pub order: i32,
    pub user: String,
    pub r#type: String,
    pub group: Option<String>,
}
impl chopin_orm::Validate for ReservedItem {}

#[test]
fn test_reserved_word_identifiers_full_crud() {
    let mut pool = PgPool::connect(test_config(), 2).unwrap();
    exec(&mut pool, r#"DROP TABLE IF EXISTS "user""#);

    let stmt = ReservedItem::create_table_stmt();
    assert!(stmt.contains(r#""type" TEXT NOT NULL"#), "{stmt}");
    assert!(!stmt.contains("r#type"), "{stmt}");
    ReservedItem::sync_schema(&mut pool).unwrap();
    // A second sync sees every (reserved-word) column and adds nothing.
    ReservedItem::sync_schema(&mut pool).unwrap();

    let mut a = ReservedItem {
        id: 0,
        order: 1,
        user: "alice".into(),
        r#type: "admin".into(),
        group: None,
    };
    a.insert(&mut pool).unwrap();
    assert!(a.id > 0);
    let mut b = ReservedItem {
        id: 0,
        order: 2,
        user: "bob".into(),
        r#type: "guest".into(),
        group: Some("g1".into()),
    };
    b.insert(&mut pool).unwrap();

    let found = ReservedItem::find()
        .filter(ReservedItemColumn::order.eq(1))
        .filter(ReservedItemColumn::r#type.eq("admin"))
        .filter(ReservedItemColumn::user.eq("alice"))
        .filter(ReservedItemColumn::group.is_null())
        .one(&mut pool)
        .unwrap()
        .expect("alice");
    assert_eq!(found, a);

    let ordered = ReservedItem::find()
        .order_by_col(ReservedItemColumn::order, Order::Desc)
        .all(&mut pool)
        .unwrap();
    assert_eq!(ordered, vec![b.clone(), a.clone()]);

    a.order = 10;
    a.group = Some("g2".into());
    a.update(&mut pool).unwrap();
    let mut changed = a.clone();
    changed.r#type = "owner".into();
    let returned = changed.update_columns(&mut pool, &["type"]).unwrap();
    assert_eq!(returned.r#type, "owner");
    assert_eq!(returned.order, 10);

    let mut am: chopin_orm::ActiveModel<ReservedItem> = returned.clone().into();
    am.set("group", "g3".to_string());
    am.save(&mut pool).unwrap();
    assert_eq!(am.inner.group.as_deref(), Some("g3"));

    let mut up = am.inner.clone();
    up.user = "alice2".into();
    up.upsert(&mut pool).unwrap();

    let page = ReservedItem::find()
        .filter(ReservedItemColumn::group.is_not_null())
        .order_by_col(ReservedItemColumn::user, Order::Asc)
        .paginate(1)
        .page(2)
        .fetch(&mut pool)
        .unwrap();
    assert_eq!(page.total, 2);
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].user, "bob");

    let mut batch = vec![ReservedItem {
        id: 0,
        order: 3,
        user: "carol".into(),
        r#type: "x".into(),
        group: None,
    }];
    chopin_orm::batch_insert(&mut batch, &mut pool).unwrap();
    assert!(batch[0].id > 0);

    b.delete(&mut pool).unwrap();
    let rest = ReservedItem::find()
        .order_by_col(ReservedItemColumn::id, Order::Asc)
        .all(&mut pool)
        .unwrap();
    assert_eq!(rest.len(), 2);
    assert_eq!(rest[0].user, "alice2");
    assert_eq!(rest[0].group.as_deref(), Some("g3"));
    assert_eq!(rest[1].user, "carol");
    exec(&mut pool, r#"DROP TABLE "user""#);
}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_sync_reserved")]
pub struct SyncReservedV1 {
    #[model(primary_key)]
    pub id: i32,
    pub name: String,
}
impl chopin_orm::Validate for SyncReservedV1 {}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_sync_reserved")]
pub struct SyncReservedV2 {
    #[model(primary_key)]
    pub id: i32,
    pub name: String,
    pub group: Option<String>,
    pub r#type: Option<i32>,
}
impl chopin_orm::Validate for SyncReservedV2 {}

#[test]
fn test_sync_schema_adds_reserved_word_columns() {
    let mut pool = PgPool::connect(test_config(), 1).unwrap();
    exec(&mut pool, "DROP TABLE IF EXISTS orm_sync_reserved");
    SyncReservedV1::sync_schema(&mut pool).unwrap();
    SyncReservedV2::sync_schema(&mut pool).unwrap();
    let mut v = SyncReservedV2 {
        id: 0,
        name: "n".into(),
        group: Some("g".into()),
        r#type: Some(3),
    };
    v.insert(&mut pool).unwrap();
    let back = SyncReservedV2::find().one(&mut pool).unwrap().unwrap();
    assert_eq!(back, v);
}

// ─── Primary keys ───────────────────────────────────────────────────────────

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_user_roles")]
pub struct UserRole {
    #[model(primary_key)]
    pub user_id: i32,
    #[model(primary_key)]
    pub role_id: i64,
    pub note: String,
}
impl chopin_orm::Validate for UserRole {}

#[test]
fn test_composite_primary_key() {
    assert!(UserRole::generated_columns().is_empty());
    let stmt = UserRole::create_table_stmt();
    assert!(!stmt.contains("SERIAL"), "{stmt}");
    assert!(
        stmt.contains(r#"PRIMARY KEY ("user_id", "role_id")"#),
        "{stmt}"
    );

    let mut pool = PgPool::connect(test_config(), 1).unwrap();
    exec(&mut pool, "DROP TABLE IF EXISTS orm_user_roles");
    UserRole::create_table(&mut pool).unwrap();

    let mut r1 = UserRole {
        user_id: 1,
        role_id: 2,
        note: "a".into(),
    };
    r1.insert(&mut pool).unwrap();
    let mut r2 = UserRole {
        user_id: 1,
        role_id: 3,
        note: "b".into(),
    };
    r2.insert(&mut pool).unwrap();
    assert_eq!((r1.user_id, r1.role_id), (1, 2));

    let mut r1b = UserRole {
        note: "a2".into(),
        ..r1.clone()
    };
    r1b.upsert(&mut pool).unwrap();
    r2.note = "b2".into();
    r2.update(&mut pool).unwrap();

    let all = UserRole::find()
        .order_by_col(UserRoleColumn::role_id, Order::Asc)
        .all(&mut pool)
        .unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].note, "a2");
    assert_eq!(all[1].note, "b2");

    r1.delete(&mut pool).unwrap();
    assert_eq!(UserRole::find().count(&mut pool).unwrap(), 1);
}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_countries")]
pub struct Country {
    #[model(primary_key, generated = false)]
    pub code: i32,
    pub name: String,
}
impl chopin_orm::Validate for Country {}

#[test]
fn test_natural_integer_primary_key() {
    assert!(Country::generated_columns().is_empty());
    let mut pool = PgPool::connect(test_config(), 1).unwrap();
    exec(&mut pool, "DROP TABLE IF EXISTS orm_countries");
    Country::create_table(&mut pool).unwrap();

    let mut us = Country {
        code: 840,
        name: "US".into(),
    };
    us.insert(&mut pool).unwrap();
    let mut zero = Country {
        code: 0,
        name: "zero".into(),
    };
    // 0 is a legitimate natural key: upsert must send it, not treat it as "new".
    zero.upsert(&mut pool).unwrap();
    let mut us2 = Country {
        code: 840,
        name: "United States".into(),
    };
    us2.upsert(&mut pool).unwrap();

    let all = Country::find()
        .order_by_col(CountryColumn::code, Order::Asc)
        .all(&mut pool)
        .unwrap();
    assert_eq!(
        all,
        vec![
            zero.clone(),
            Country {
                code: 840,
                name: "United States".into()
            }
        ]
    );
}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_upsert_gen")]
pub struct UpsertGen {
    #[model(primary_key)]
    pub id: i32,
    pub name: String,
}
impl chopin_orm::Validate for UpsertGen {}

#[test]
fn test_upsert_new_rows_get_generated_keys() {
    let mut pool = PgPool::connect(test_config(), 1).unwrap();
    exec(&mut pool, "DROP TABLE IF EXISTS orm_upsert_gen");
    UpsertGen::create_table(&mut pool).unwrap();

    let mut a = UpsertGen {
        id: 0,
        name: "a".into(),
    };
    a.upsert(&mut pool).unwrap();
    let mut b = UpsertGen {
        id: 0,
        name: "b".into(),
    };
    b.upsert(&mut pool).unwrap();
    assert!(a.id > 0 && b.id > 0 && a.id != b.id);

    a.name = "a2".into();
    a.upsert(&mut pool).unwrap();

    let all = UpsertGen::find()
        .order_by_col(UpsertGenColumn::id, Order::Asc)
        .all(&mut pool)
        .unwrap();
    assert_eq!(all, vec![a, b]);
}

// ─── Placeholders, IN lists, LIKE, pagination ───────────────────────────────

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_page_test")]
pub struct PageItem {
    #[model(primary_key)]
    pub id: i32,
    pub name: String,
    pub bucket: i32,
}
impl chopin_orm::Validate for PageItem {}

#[test]
fn test_pagination_and_count() {
    let mut pool = PgPool::connect(test_config(), 1).unwrap();
    exec(&mut pool, "DROP TABLE IF EXISTS orm_page_test");
    PageItem::create_table(&mut pool).unwrap();
    let mut items: Vec<PageItem> = (0..25)
        .map(|i| PageItem {
            id: 0,
            name: format!("item{:02}", i),
            bucket: i % 3,
        })
        .collect();
    chopin_orm::batch_insert(&mut items, &mut pool).unwrap();

    // raw ORDER BY + paginate: count must not carry ORDER BY
    let page = PageItem::find()
        .order_by("name")
        .paginate(10)
        .page(3)
        .fetch(&mut pool)
        .unwrap();
    assert_eq!(page.total, 25);
    assert_eq!(page.total_pages, 3);
    assert_eq!(page.items.len(), 5);
    assert_eq!(page.items[0].name, "item20");

    // count ignores LIMIT/OFFSET
    let n = PageItem::find()
        .order_by_col(PageItemColumn::name, Order::Asc)
        .limit(3)
        .offset(20)
        .count(&mut pool)
        .unwrap();
    assert_eq!(n, 25);

    // count with GROUP BY counts groups
    let groups = PageItem::find()
        .select_only(vec![PageItemColumn::bucket.count()])
        .group_by_col(PageItemColumn::bucket)
        .count(&mut pool)
        .unwrap();
    assert_eq!(groups, 3);

    // filtered count with a HAVING parameter
    let big_groups = PageItem::find()
        .filter(PageItemColumn::bucket.gte(0))
        .group_by_col(PageItemColumn::bucket)
        .having(("COUNT(*) > {}", vec![8i64.to_sql()]))
        .count(&mut pool)
        .unwrap();
    assert_eq!(big_groups, 1); // bucket 0 has 9 rows, the others 8

    assert!(PageItem::find().paginate(0).fetch(&mut pool).is_err());
    assert!(
        PageItem::find()
            .paginate(usize::MAX / 2)
            .page(3)
            .fetch(&mut pool)
            .is_err()
    );
}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_ph_test")]
pub struct PhItem {
    #[model(primary_key)]
    pub id: i32,
    pub name: String,
    pub tags: Vec<String>,
}
impl chopin_orm::Validate for PhItem {}

#[test]
fn test_placeholder_combinations_against_database() {
    let mut pool = PgPool::connect(test_config(), 1).unwrap();
    exec(&mut pool, "DROP TABLE IF EXISTS orm_ph_test");
    PhItem::create_table(&mut pool).unwrap();
    let mut rows = vec![
        PhItem {
            id: 0,
            name: "50%_off".into(),
            tags: vec![],
        },
        PhItem {
            id: 0,
            name: "500 off".into(),
            tags: vec!["x".into()],
        },
    ];
    chopin_orm::batch_insert(&mut rows, &mut pool).unwrap();
    let (first, second) = (rows[0].id, rows[1].id);

    // DSL ($1) followed by a tuple filter written with its own `$1`.
    let hit = PhItem::find()
        .filter(PhItemColumn::name.eq("50%_off"))
        .filter(("id = $1", vec![first.to_sql()]))
        .all(&mut pool)
        .unwrap();
    assert_eq!(hit.len(), 1);

    // `{}` inside a string literal is SQL text, not a placeholder.
    let empty_tags = PhItem::find()
        .filter(("tags = '{}' AND id <> {}", vec![second.to_sql()]))
        .all(&mut pool)
        .unwrap();
    assert_eq!(empty_tags.len(), 1);
    assert_eq!(empty_tags[0].id, first);

    // empty IN / NOT IN lists
    let none = PhItem::find()
        .filter(PhItemColumn::id.is_in(Vec::<i32>::new()))
        .all(&mut pool)
        .unwrap();
    assert!(none.is_empty());
    let all = PhItem::find()
        .filter(PhItemColumn::id.not_in(Vec::<i32>::new()))
        .all(&mut pool)
        .unwrap();
    assert_eq!(all.len(), 2);

    // LIKE helpers escape wildcards: "50%_" must not match "500 off".
    let like = PhItem::find()
        .filter(PhItemColumn::name.starts_with("50%_"))
        .all(&mut pool)
        .unwrap();
    assert_eq!(like.len(), 1);
    assert_eq!(like[0].id, first);

    // user-supplied sort column is whitelisted
    let sorted = PhItem::find()
        .order_by_column("id", "desc".parse().unwrap())
        .unwrap()
        .all(&mut pool)
        .unwrap();
    assert_eq!(sorted[0].id, second);
    assert!(
        PhItem::find()
            .order_by_column("name; DROP TABLE orm_ph_test", Order::Asc)
            .is_err()
    );
}

// ─── Joins ──────────────────────────────────────────────────────────────────

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_join_authors", has_many(JoinPost, fk = "writer_id"))]
pub struct JoinAuthor {
    #[model(primary_key)]
    pub author_no: i32,
    pub name: String,
}
impl chopin_orm::Validate for JoinAuthor {}

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_join_posts")]
pub struct JoinPost {
    #[model(primary_key)]
    pub id: i32,
    pub name: String,
    #[model(belongs_to(JoinAuthor))]
    pub writer_id: i32,
}
impl chopin_orm::Validate for JoinPost {}

#[test]
fn test_join_child_and_parent() {
    let mut pool = PgPool::connect(test_config(), 1).unwrap();
    exec(&mut pool, "DROP TABLE IF EXISTS orm_join_posts");
    exec(&mut pool, "DROP TABLE IF EXISTS orm_join_authors");
    let stmt = JoinPost::create_table_stmt();
    assert!(
        stmt.contains(r#"FOREIGN KEY ("writer_id") REFERENCES "orm_join_authors" ("author_no")"#),
        "{stmt}"
    );
    JoinAuthor::create_table(&mut pool).unwrap();
    JoinPost::create_table(&mut pool).unwrap();

    let mut alice = JoinAuthor {
        author_no: 0,
        name: "alice".into(),
    };
    alice.insert(&mut pool).unwrap();
    let mut bob = JoinAuthor {
        author_no: 0,
        name: "bob".into(),
    };
    bob.insert(&mut pool).unwrap();
    for (title, writer) in [
        ("p1", alice.author_no),
        ("p2", alice.author_no),
        ("p3", bob.author_no),
    ] {
        JoinPost {
            id: 0,
            name: title.into(),
            writer_id: writer,
        }
        .insert(&mut pool)
        .unwrap();
    }

    // Both tables have a `name` column: the select list must be qualified.
    let authors = JoinAuthor::find()
        .join_child::<JoinPost>()
        .filter(JoinAuthorColumn::name.eq("alice"))
        .all(&mut pool)
        .unwrap();
    assert_eq!(authors.len(), 2); // one row per child
    assert!(authors.iter().all(|a| a == &alice));

    let posts = JoinPost::find()
        .join_parent::<JoinAuthor>()
        .filter(JoinPostColumn::name.neq("p2"))
        .filter(("\"orm_join_authors\".\"name\" = {}", vec!["alice".to_sql()]))
        .all(&mut pool)
        .unwrap();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].name, "p1");

    let n = JoinPost::find()
        .join_parent::<JoinAuthor>()
        .count(&mut pool)
        .unwrap();
    assert_eq!(n, 3);

    assert_eq!(posts[0].fetch_writer(&mut pool).unwrap().unwrap(), alice);
    let alice_posts = alice.fetch_joinposts(&mut pool).unwrap();
    assert_eq!(alice_posts.len(), 2);
}

// ─── Extra column types ─────────────────────────────────────────────────────

#[derive(Model, Debug, Clone, PartialEq)]
#[model(table_name = "orm_more_types")]
pub struct MoreTypes {
    #[model(primary_key)]
    pub id: i64,
    pub small: i16,
    pub real: f32,
    pub blob: Vec<u8>,
    pub maybe_blob: Option<Vec<u8>>,
    pub tags: Vec<String>,
    pub nums: Vec<i32>,
    #[model(sql_type = "VARCHAR(32)")]
    pub code: String,
}
impl chopin_orm::Validate for MoreTypes {}

#[test]
fn test_more_column_types_roundtrip() {
    let mut pool = PgPool::connect(test_config(), 1).unwrap();
    exec(&mut pool, "DROP TABLE IF EXISTS orm_more_types");
    let stmt = MoreTypes::create_table_stmt();
    for frag in [
        r#""small" SMALLINT NOT NULL"#,
        r#""real" REAL NOT NULL"#,
        r#""blob" BYTEA NOT NULL"#,
        r#""maybe_blob" BYTEA,"#,
        r#""tags" TEXT[] NOT NULL"#,
        r#""nums" INT[] NOT NULL"#,
        r#""code" VARCHAR(32) NOT NULL"#,
    ] {
        assert!(stmt.contains(frag), "missing {frag} in {stmt}");
    }
    MoreTypes::create_table(&mut pool).unwrap();
    let mut v = MoreTypes {
        id: 0,
        small: -7,
        real: 1.5,
        blob: vec![0, 1, 255],
        maybe_blob: None,
        tags: vec!["a".into(), "b c".into()],
        nums: vec![1, -2, 3],
        code: "XY".into(),
    };
    v.insert(&mut pool).unwrap();
    let back = MoreTypes::find().one(&mut pool).unwrap().unwrap();
    assert_eq!(back, v);
}

// ─── Migrations ─────────────────────────────────────────────────────────────

struct SqlMigration {
    name: &'static str,
    up: &'static [&'static str],
    down: &'static [&'static str],
}

impl Migration for SqlMigration {
    fn name(&self) -> &'static str {
        self.name
    }
    fn up(&self, executor: &mut dyn Executor) -> OrmResult<()> {
        for sql in self.up {
            executor.execute(sql, &[])?;
        }
        Ok(())
    }
    fn down(&self, executor: &mut dyn Executor) -> OrmResult<()> {
        for sql in self.down {
            executor.execute(sql, &[])?;
        }
        Ok(())
    }
}

static MIG_A: SqlMigration = SqlMigration {
    name: "orm_it_001_a",
    up: &[
        "CREATE TABLE orm_mig_a (id INT)",
        "INSERT INTO orm_mig_runs VALUES ('a')",
    ],
    down: &["DROP TABLE orm_mig_a"],
};
static MIG_B: SqlMigration = SqlMigration {
    name: "orm_it_002_b",
    up: &[
        "CREATE TABLE orm_mig_b (id INT)",
        "INSERT INTO orm_mig_runs VALUES ('b')",
    ],
    down: &["DROP TABLE orm_mig_b"],
};
static MIG_BROKEN: SqlMigration = SqlMigration {
    name: "orm_it_003_broken",
    up: &[
        "CREATE TABLE orm_mig_partial (id INT)",
        "INSERT INTO orm_mig_runs VALUES ('c')",
        "SELECT * FROM orm_mig_table_that_does_not_exist",
    ],
    down: &[],
};

fn count_rows(pool: &mut PgPool, sql: &str) -> i64 {
    let rows = pool.get().unwrap().query(sql, &[]).unwrap();
    match rows[0].get(0).unwrap() {
        chopin_pg::PgValue::Int8(n) => n,
        other => panic!("unexpected {other:?}"),
    }
}

fn applied(pool: &mut PgPool, all: &[&dyn Migration]) -> Vec<bool> {
    MigrationManager::status(pool, all)
        .unwrap()
        .iter()
        .map(|s| s.applied)
        .collect()
}

#[test]
fn test_migrations_locking_atomicity_and_steps() {
    let mut pool = PgPool::connect(test_config(), 3).unwrap();
    MigrationManager::ensure_migrations_table(&mut pool).unwrap();
    exec(
        &mut pool,
        "DELETE FROM __chopin_migrations WHERE name LIKE 'orm_it_%'",
    );
    for t in ["orm_mig_a", "orm_mig_b", "orm_mig_partial", "orm_mig_runs"] {
        exec(&mut pool, &format!("DROP TABLE IF EXISTS {t}"));
    }
    exec(&mut pool, "CREATE TABLE orm_mig_runs (name TEXT)");

    // Several "app instances" migrate at once: each migration runs once.
    let handles: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(|| {
                let mut pool = PgPool::connect(test_config(), 3).unwrap();
                MigrationManager::up(&mut pool, &[&MIG_A, &MIG_B])
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap().unwrap();
    }
    let runs = "SELECT COUNT(*) FROM orm_mig_runs WHERE name = ";
    assert_eq!(count_rows(&mut pool, &format!("{runs}'a'")), 1);
    assert_eq!(count_rows(&mut pool, &format!("{runs}'b'")), 1);

    // A failing migration leaves neither schema changes nor a ledger row.
    let all: [&dyn Migration; 3] = [&MIG_A, &MIG_B, &MIG_BROKEN];
    assert!(MigrationManager::up(&mut pool, &all).is_err());
    let relation = "SELECT COUNT(*) FROM pg_class WHERE relname = ";
    assert_eq!(
        count_rows(&mut pool, &format!("{relation}'orm_mig_partial'")),
        0
    );
    assert_eq!(count_rows(&mut pool, &format!("{runs}'c'")), 0);
    assert_eq!(applied(&mut pool, &all), vec![true, true, false]);

    // Inside a caller's transaction the migration nests in a savepoint and
    // the transaction stays usable.
    {
        let mut conn = pool.get().unwrap();
        let mut tx = chopin_orm::Transaction::begin(&mut conn).unwrap();
        assert!(MigrationManager::up(&mut tx, &all).is_err());
        tx.execute("SELECT 1", &[]).unwrap();
        tx.rollback().unwrap();
    }
    assert_eq!(
        count_rows(&mut pool, &format!("{relation}'orm_mig_partial'")),
        0
    );

    // Revert one step: only the last applied migration (B).
    assert_eq!(MigrationManager::down_steps(&mut pool, &all, 1).unwrap(), 1);
    assert_eq!(applied(&mut pool, &all), vec![true, false, false]);
    assert_eq!(count_rows(&mut pool, &format!("{relation}'orm_mig_b'")), 0);

    // `down` reverts everything that is left.
    MigrationManager::down(&mut pool, &all).unwrap();
    assert_eq!(applied(&mut pool, &all), vec![false, false, false]);
    exec(&mut pool, "DROP TABLE orm_mig_runs");
}

#[cfg(all(feature = "chrono", feature = "decimal"))]
mod feature_types {
    use super::{exec, test_config};
    use chopin_orm::Model;
    use chopin_pg::PgPool;

    #[derive(Model, Debug, Clone, PartialEq)]
    #[model(table_name = "orm_feature_types")]
    pub struct Stamped {
        #[model(primary_key)]
        pub id: i32,
        pub at: chrono::NaiveDateTime,
        pub price: rust_decimal::Decimal,
        pub maybe_at: Option<chrono::NaiveDateTime>,
    }
    impl chopin_orm::Validate for Stamped {}

    #[test]
    fn test_chrono_and_decimal_columns() {
        let stmt = Stamped::create_table_stmt();
        assert!(stmt.contains(r#""at" TIMESTAMP NOT NULL"#), "{stmt}");
        assert!(stmt.contains(r#""price" NUMERIC NOT NULL"#), "{stmt}");
        let mut pool = PgPool::connect(test_config(), 1).unwrap();
        exec(&mut pool, "DROP TABLE IF EXISTS orm_feature_types");
        Stamped::create_table(&mut pool).unwrap();
        let at = chrono::NaiveDate::from_ymd_opt(2024, 2, 29)
            .unwrap()
            .and_hms_micro_opt(12, 34, 56, 789)
            .unwrap();
        let mut v = Stamped {
            id: 0,
            at,
            price: "12.3450".parse().unwrap(),
            maybe_at: None,
        };
        v.insert(&mut pool).unwrap();
        let back = Stamped::find().one(&mut pool).unwrap().unwrap();
        assert_eq!(back, v);
    }
}
