//! Opening a prepared City database for reading.
use rusqlite::{Connection, OpenFlags, Result, config::DbConfig};
use std::path::Path;

/// A read-only connection whose prepared statements keep their plan.
///
/// City stores carry sampled statistics (`sqlite_stat4`). With them, SQLite
/// parses and plans a prepared statement again each time a new value is bound,
/// because the value might favor another index. Lookups repeated for every
/// trip, stop or shape then spend most of their time in the SQL parser. City
/// queries always look up by the same keys, so one plan serves every value.
pub fn open_reader(path: impl AsRef<Path>) -> Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_QPSG, true)?;
    Ok(db)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::StatementStatus;

    #[test]
    fn a_repeated_lookup_is_planned_once() {
        let path = std::env::temp_dir().join(format!("vigo-reader-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE calls(trip TEXT, at INTEGER, stop TEXT);
            CREATE INDEX calls_trip ON calls(trip, at);
            CREATE INDEX calls_stop ON calls(stop, at);
            WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<999)
            INSERT INTO calls SELECT 'T'||(i%50), i, 'S'||(i%7) FROM n;
            ANALYZE;",
        )
        .unwrap();
        drop(db);
        let planned_again = |db: &Connection| {
            let mut lookup = db
                .prepare("SELECT COUNT(*) FROM calls WHERE trip=?1 AND at>=?2")
                .unwrap();
            for trip in 0..50 {
                let count: i64 = lookup
                    .query_row((format!("T{trip}"), 0), |row| row.get(0))
                    .unwrap();
                assert_eq!(count, 20);
            }
            lookup.get_status(StatementStatus::RePrepare)
        };
        let ordinary = Connection::open(&path).unwrap();
        let reader = open_reader(&path).unwrap();
        let counts = (planned_again(&ordinary), planned_again(&reader));
        assert!(reader.execute("DELETE FROM calls", []).is_err());
        drop((ordinary, reader));
        std::fs::remove_file(&path).unwrap();
        assert!(counts.0 >= 49, "the bundled SQLite no longer plans again");
        assert_eq!(counts.1, 0);
    }
}
