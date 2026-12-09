#[cfg(not(target_arch = "wasm32"))]
use std::{path::PathBuf, str::FromStr};
#[cfg(not(target_arch = "wasm32"))]
use crate::sql::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};

pub mod address;
pub mod auth;
pub mod conversations;
pub mod favourites;
pub mod ffi_stores;
pub mod group_messages;
pub mod group_stores;
pub mod history_keys;
pub mod keyvalue;
pub mod message_requests;
pub mod messages;
pub mod migrations;
pub mod own_devices;
pub mod search;
pub mod stores;

#[cfg(test)]
mod security_tests;

/// Write transactions must start with `begin_with("BEGIN IMMEDIATE")`: a deferred transaction
/// that reads before writing fails at once with `database is locked` (SQLITE_BUSY_SNAPSHOT) when
/// another connection commits in between, without waiting for `busy_timeout`.
#[cfg(not(target_arch = "wasm32"))]
pub async fn setup_pool(url: &str, max_connections: u32) -> Result<crate::sql::SqlitePool, crate::sql::Error> {
    let opts = SqliteConnectOptions::from_str(url)?
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(10))
        // Overwrite deleted content with zeros so removed key material (epoch secrets, history
        // keys, sessions) does not linger in free pages / the WAL.
        .pragma("secure_delete", "ON");

    let pool = SqlitePoolOptions::new()
        .max_connections(max_connections)
        // A connection must not go back to the pool inside a transaction: it would keep the
        // database's write lock (every other connection, and the next client opened on the same
        // file, fails with `database is locked` after `busy_timeout`), and whatever runs on it
        // next would run inside a transaction nobody commits. sqlx leaves one behind when a
        // `begin_with` future is dropped after its BEGIN ran but before the `Transaction` existed
        // (a task aborted by `dispose`). Closing the connection rolls that transaction back.
        .after_release(|conn, _| {
            Box::pin(async move {
                use sqlx::Connection as _;
                if !conn.is_in_transaction() {
                    return Ok(true);
                }
                // A dropped `Transaction` queued its rollback: let the connection run it first.
                conn.ping().await?;
                Ok(!conn.is_in_transaction())
            })
        })
        .connect_with(opts)
        .await?;
    Ok(pool)
}

#[cfg(not(target_arch = "wasm32"))]
pub async fn setup_pool_from_path(
    pathname: &str,
    max_connections: u32,
) -> anyhow::Result<crate::sql::SqlitePool> {
    let path = PathBuf::from(&pathname);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let url = format!("sqlite://file:{}?mode=rwc", pathname);
    let pool = setup_pool(&url, max_connections).await?;
    migrations::run_migrations(&pool).await?;

    Ok(pool)
}

/// In the browser the database lives in OPFS: the same schema and migrations, one connection
/// and no WAL (see `crate::sql`). `max_connections` is ignored.
#[cfg(target_arch = "wasm32")]
pub async fn setup_pool(url: &str, _max_connections: u32) -> Result<crate::sql::SqlitePool, crate::sql::Error> {
    let name = url
        .trim_start_matches("sqlite://")
        .trim_start_matches("sqlite:")
        .trim_start_matches("file:");
    let name = name.split('?').next().unwrap_or(name);
    crate::sql::SqlitePool::open(name).await
}

#[cfg(target_arch = "wasm32")]
pub async fn setup_pool_from_path(
    pathname: &str,
    _max_connections: u32,
) -> anyhow::Result<crate::sql::SqlitePool> {
    let pool = crate::sql::SqlitePool::open(pathname).await?;
    migrations::run_migrations(&pool).await?;
    Ok(pool)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use sqlx::Connection as _;
    use std::task::Poll;
    use std::time::Duration;

    /// A database file of its own (WAL needs a file: an in-memory database is private to its
    /// connection), removed afterwards.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn scratch_pool() -> anyhow::Result<(Scratch, String, crate::sql::SqlitePool)> {
        let dir = Scratch(std::env::temp_dir().join(format!("firefly-pool-{}-{}", std::process::id(), rand::random::<u64>())));
        std::fs::create_dir_all(&dir.0)?;
        let url = format!("sqlite://file:{}?mode=rwc", dir.0.join("db.sqlite").display());
        let pool = setup_pool(&url, 1).await?;
        crate::sql::query("CREATE TABLE t (v INTEGER)").execute(&pool).await?;
        Ok((dir, url, pool))
    }

    /// Writes through `pool` the way the stores do.
    async fn write(pool: &crate::sql::SqlitePool) -> anyhow::Result<()> {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        crate::sql::query("INSERT INTO t (v) VALUES (1)").execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// What a `begin_with` dropped after its BEGIN ran, before the `Transaction` existed, leaves
    /// behind: a connection inside a transaction nobody can end, released to the pool. It must be
    /// closed, not kept idle holding the write lock.
    #[tokio::test]
    async fn a_connection_released_inside_a_transaction_is_closed() -> anyhow::Result<()> {
        let (_dir, url, pool) = scratch_pool().await?;
        {
            let mut conn = pool.acquire().await?;
            crate::sql::query("CREATE TEMP TABLE marker (v INTEGER)").execute(&mut *conn).await?;
            std::mem::forget(conn.begin_with("BEGIN IMMEDIATE").await?);
        }

        // The next client of the file (an app restarted on it) can write...
        write(&setup_pool(&url, 1).await?).await?;
        // ...and the pool replaced the connection (the marker was a table of the closed one).
        let mut conn = pool.acquire().await?;
        assert!(crate::sql::query("SELECT v FROM temp.marker").fetch_optional(&mut *conn).await.is_err());
        drop(conn);
        write(&pool).await
    }

    /// A `Transaction` dropped without commit rolls back and keeps its connection pooled.
    #[tokio::test]
    async fn a_dropped_transaction_keeps_its_connection() -> anyhow::Result<()> {
        let (_dir, url, pool) = scratch_pool().await?;
        {
            let mut conn = pool.acquire().await?;
            crate::sql::query("CREATE TEMP TABLE marker (v INTEGER)").execute(&mut *conn).await?;
        }
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        crate::sql::query("INSERT INTO t (v) VALUES (1)").execute(&mut *tx).await?;
        drop(tx);

        write(&setup_pool(&url, 1).await?).await?;
        let mut conn = pool.acquire().await?;
        // The same connection: its temp table is still there.
        crate::sql::query("SELECT v FROM temp.marker").fetch_optional(&mut *conn).await?;
        let rows: i64 = crate::sql::query_scalar("SELECT count(*) FROM t").fetch_one(&mut *conn).await?;
        assert_eq!(rows, 1, "the dropped transaction's insert was rolled back");
        Ok(())
    }

    /// `dispose` aborts the receive task wherever it is, also inside `begin_with`. Dropped at any
    /// point it suspends at, it must leave the database writable for the next client of the file.
    /// Between the BEGIN and the `Transaction` (sqlx's `begin_with` awaits the connection once
    /// more there) it used to leave the transaction open on a pooled connection.
    #[tokio::test]
    async fn begin_with_dropped_anywhere_leaves_the_database_writable() -> anyhow::Result<()> {
        let (_dir, url, pool) = scratch_pool().await?;
        let next_client = setup_pool(&url, 1).await?;
        for polls in 1..=20 {
            // Every attempt starts the same way: from an idle connection, as in a running client.
            drop(pool.acquire().await?);
            tokio::time::timeout(Duration::from_secs(5), async {
                while pool.num_idle() == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;

            let mut begin = Box::pin(pool.begin_with("BEGIN IMMEDIATE"));
            for _ in 0..polls {
                if let Poll::Ready(tx) = futures::poll!(begin.as_mut()) {
                    // Dropped at every point it suspended at, before it completed.
                    tx?.rollback().await?;
                    return Ok(());
                }
                // Let the connection's worker thread finish what this poll asked of it.
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            drop(begin);
            write(&next_client).await?;
        }
        anyhow::bail!("begin_with did not complete")
    }
}
