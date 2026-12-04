//! One statement, one transaction.
//!
//! sqlx sends a parameterised query in two round trips: Parse (then Sync), and only then Bind + Execute.
//! Supabase's transaction pooler (port 6543) may hand our server connection to another client at that Sync,
//! so the Bind meets someone else's unnamed statement, or none, and the request fails with a 500
//! ("bind message supplies N parameters, but prepared statement \"\" requires M"). `.persistent(false)`
//! does not prevent this. Inside a transaction the pooler keeps one server connection until COMMIT.
//!
//! So: never run a query directly on the pool. Use `Pinned(pool)`, or an explicit `pool.begin()`.

use futures_util::{
    FutureExt, StreamExt, TryStreamExt,
    future::BoxFuture,
    stream::{self, BoxStream},
};
use sqlx::{Describe, Either, Error, Execute, Executor, PgPool, Postgres, postgres::{PgQueryResult, PgRow, PgStatement, PgTypeInfo}};

/// An executor that wraps each statement in its own transaction (rolled back if the statement fails).
#[derive(Debug, Clone, Copy)]
pub struct Pinned<'p>(pub &'p PgPool);

impl<'p> Executor<'p> for Pinned<'p> {
    type Database = Postgres;

    // Rows are collected before COMMIT: nothing is handed to the caller unless the commit succeeded.
    fn fetch_many<'e, 'q: 'e, E>(self, query: E) -> BoxStream<'e, Result<Either<PgQueryResult, PgRow>, Error>>
    where
        'p: 'e,
        E: 'q + Execute<'q, Postgres>,
    {
        stream::once(async move {
            let mut tx = self.0.begin().await?;
            let items: Vec<_> = (&mut *tx).fetch_many(query).try_collect().await?;
            tx.commit().await?;
            Ok::<_, Error>(stream::iter(items.into_iter().map(Ok)))
        })
        .try_flatten()
        .boxed()
    }

    fn fetch_optional<'e, 'q: 'e, E>(self, query: E) -> BoxFuture<'e, Result<Option<PgRow>, Error>>
    where
        'p: 'e,
        E: 'q + Execute<'q, Postgres>,
    {
        async move {
            let mut tx = self.0.begin().await?;
            let row = (&mut *tx).fetch_optional(query).await?;
            tx.commit().await?;
            Ok(row)
        }
        .boxed()
    }

    fn prepare_with<'e, 'q: 'e>(self, sql: &'q str, parameters: &'e [PgTypeInfo]) -> BoxFuture<'e, Result<PgStatement<'q>, Error>>
    where
        'p: 'e,
    {
        self.0.prepare_with(sql, parameters)
    }

    fn describe<'e, 'q: 'e>(self, sql: &'q str) -> BoxFuture<'e, Result<Describe<Postgres>, Error>>
    where
        'p: 'e,
    {
        self.0.describe(sql)
    }
}

#[cfg(test)]
mod tests {
    /// A query run straight on the pool works in tests and fails at random in production.
    #[test]
    fn no_query_runs_directly_on_the_pool() {
        let sources = [
            include_str!("agent.rs"),
            include_str!("data.rs"),
            include_str!("news.rs"),
            include_str!("store.rs"),
            include_str!("trash.rs"),
            include_str!("../api/db_ping.rs"),
        ];
        for source in sources {
            for method in ["execute", "fetch", "fetch_all", "fetch_one", "fetch_optional"] {
                assert!(!source.contains(&format!(".{method}(pool)")), ".{method}(pool): use Pinned(pool)");
            }
            assert!(!source.contains("pool.acquire()"), "pool.acquire(): use pool.begin()");
        }
    }
}
