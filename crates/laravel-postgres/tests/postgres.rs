use laravel::db::{self, Value, col, exists, expr};
use laravel::model::model;
use laravel_postgres::{self as pg, Insert, ProjectExt, SelectExt, Update, Wait};

#[model(table = "extension_items")]
struct Item {
    id: i64,
    name: String,
    finished: Option<bool>,
    revision: i64,
}

#[derive(db::FromRow)]
struct Revisions {
    before: i64,
    after: i64,
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database; use tests/persistence_acceptance.py"]
async fn structured_clauses() -> laravel::Result<()> {
    let url = std::env::var("DATABASE_URL").expect("disposable PostgreSQL URL");
    laravel::Application::configure()
        .with_env("DB_CONNECTION", "postgres")
        .with_env("DATABASE_URL", url)
        .create()
        .scope(async || {
            db::query!("create table extension_items (
                id bigint generated always as identity primary key, name text not null,
                finished boolean, revision bigint not null
            )").statement().await?;
            db::query!("create unique index extension_active on extension_items (name) where finished is null")
                .statement().await?;
            let name = "exact $1 'name'";
            let insert = |revision| Insert::new().value(Item::name, name).value(Item::revision, revision);
            let upsert = |revision, expected| {
                insert(revision).conflict_update(
                    &["name"], Some(col("finished").is_null()),
                    Update::new().expression(Item::revision, db::excluded("revision")).filter(Item::revision.eq(expected)),
                    [Item::id],
                )
            };
            let first = upsert(1_i64, 0_i64)?;
            assert_eq!(first.sql(), concat!(
                "insert into \"extension_items\" (\"name\", \"revision\") values ($1, $2)",
                " on conflict (\"name\") where (\"finished\" is null) do update set ",
                "\"revision\" = \"excluded\".\"revision\" where (\"extension_items\".\"revision\" = $3)",
                " returning \"extension_items\".\"id\"",
            ));
            assert!(matches!(first.bindings(), [Value::Text(Some(text)), Value::BigInteger(Some(1)), Value::BigInteger(Some(0))] if text == name));
            let id = first.query()?.scalar::<i64>().await?.unwrap();
            assert!(upsert(9_i64, 0_i64)?.query()?.scalar::<i64>().await?.is_none());
            assert_eq!(upsert(2_i64, 1_i64)?.query()?.scalar::<i64>().await?, Some(id));
            let changed = Update::new().set(Item::revision, 3_i64).filter(Item::id.eq(id))
                .returning((col("old.revision").alias("before"), col("new.revision").alias("after")))?;
            assert!(matches!(changed.bindings(), [Value::BigInteger(Some(3)), Value::BigInteger(Some(_))]));
            let revisions = changed.query()?.select_one_as::<Revisions>().await?.unwrap();
            assert_eq!((revisions.before, revisions.after), (2, 3));

            let source = Item::query()
                .filter(Item::id.eq(id))
                .project((Item::name, expr(true), Item::revision));
            let second = Insert::<Item>::from_select(&["name", "finished", "revision"], &source, [Item::id])?
                .query()?.scalar::<i64>().await?.unwrap();
            assert_ne!(id, second);
            assert_eq!(Item::query().find(second).await?.unwrap().name, name);

            let mut holder = db::begin().await?;
            let mut contender = db::default_connection()?.outside_transaction().begin().await?;
            let correlated = db::table("extension_items as other")
                .filter(col("other.id").eq(Item::id))
                .select(["other.id"]);
            let candidate = || {
                Ok::<_, laravel::Error>(Item::query()
                    .filter(exists(Item::query()) & !exists(Item::query().filter(Item::id.eq(-1_i64))))
                    .project([Item::id])
                    .cross_join(pg::lateral(&correlated, "matched")?)
                    .order_by(Item::id.asc()).limit(1))
            };
            let locked = candidate()?.no_key_update_of("extension_items", Wait::SkipLocked)?;
            assert!(locked.sql().contains("cross join lateral (select"));
            assert!(locked.sql().ends_with("limit 1 for no key update of \"extension_items\" skip locked"));
            assert!(matches!(locked.bindings(), [Value::BigInteger(Some(-1))]));
            assert_eq!(locked.on(&mut holder)?.scalar::<i64>().await?, Some(id));
            // A NO KEY UPDATE lock must not block key-share/FK readers.
            assert_eq!(db::query!(contender,
                "select id from extension_items where id={id} for key share nowait"
            ).scalar::<i64>().await?, Some(id));
            let next = candidate()?.no_key_update_of("extension_items", Wait::SkipLocked)?;
            assert_eq!(next.on(&mut contender)?.scalar::<i64>().await?, Some(second));
            contender.rollback().await?;
            holder.rollback().await?;

            let update = Update::new().expression(Item::revision, col("chosen.next"))
                .filter(Item::id.eq(id))
                .from_cte_projection("chosen", [expr(7_i64).alias("next")])?;
            assert!(matches!(update.bindings(), [Value::BigInteger(Some(7)), Value::BigInteger(Some(_))]));
            let mut tx = db::begin().await?;
            assert_eq!(update.on(&mut tx)?.update().await?, 1);
            tx.rollback().await?;
            assert_eq!(Item::query().find(id).await?.unwrap().revision, 3);

            let key = "document '$1'";
            let document = pg::json_object([(key, pg::text_literal(name)?)])?;
            let extracted = pg::select([pg::json_field(document, key)?.alias("extracted")])?;
            assert!(extracted.sql().contains(" ->> "));
            assert!(extracted.bindings().is_empty());
            assert_eq!(extracted.query()?.scalar::<String>().await?.as_deref(), Some(name));

            db::transaction(async |tx| {
                let lock = pg::share_row_exclusive(&["extension_items"])?;
                assert_eq!(lock.sql(), "lock table \"extension_items\" in share row exclusive mode");
                lock.on(tx)?.statement().await?;
                assert_eq!(db::query!(tx,
                    "select mode from pg_locks where pid = pg_backend_pid()
                       and relation = 'extension_items'::regclass and mode = 'ShareRowExclusiveLock'"
                ).scalar::<String>().await?.as_deref(), Some("ShareRowExclusiveLock"));

                assert!(Insert::<Item>::batch([])?.is_none());
                assert!(Insert::batch([insert(8), Insert::new().value(Item::name, "missing")]).is_err());
                let batch = Insert::batch([insert(10), Insert::new().value(Item::name, "next").value(Item::revision, 11_i64)])?
                    .unwrap().ignore_conflicts()?;
                assert!(batch.sql().ends_with("values ($1, $2), ($3, $4) on conflict do nothing"));
                assert!(matches!(batch.bindings(), [
                    Value::Text(Some(first)), Value::BigInteger(Some(10)),
                    Value::Text(Some(second)), Value::BigInteger(Some(11)),
                ] if first == name && second == "next"));
                assert_eq!(batch.on(tx)?.insert().await?.rows_affected(), 1);
                let latest = Item::query().filter(Item::revision.ge(0_i64))
                    .order_by(Item::name.asc()).order_by(Item::revision.desc())
                    .project((Item::name, expr(true), Item::revision));
                assert!(pg::distinct_on(&latest.clone().distinct(), [Item::name]).is_err());
                let latest = pg::distinct_on(&latest, [Item::name])?;
                let copy = Insert::<Item>::from_query(&["name", "finished", "revision"], latest, [Item::revision])?;
                assert!(copy.sql().contains("select distinct on (\"extension_items\".\"name\")"));
                assert!(matches!(copy.bindings(), [Value::Boolean(Some(true)), Value::BigInteger(Some(0))]));
                assert_eq!(copy.on(tx)?.select_as::<i64>().await?, [3, 11]);

                let timestamp = pg::call(pg::Function::Named("to_timestamp"), [
                    pg::cast(pg::text_literal("0.123001")?, pg::Cast::Double)?,
                ])?;
                let milliseconds = pg::select([pg::epoch_milliseconds_ceil(timestamp)?])?;
                assert_eq!(milliseconds.on(tx)?.scalar::<i64>().await?, Some(124));
                Ok(())
            }).await?;
            Ok(())
        })
        .await
}
