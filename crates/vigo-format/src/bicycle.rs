//! Compact bicycle tables of a street store.
//!
//! A bicycle edge repeats its neighbors: it starts where the last one ended,
//! its opposite direction has the same length, and the edges of a way share
//! their attributes. A compact store keeps each stretch of equal edges once,
//! as a run over points in the order they are ridden, and a node's place in
//! the walking network beside its coordinates. `bike_edges` and
//! `bike_walk_nodes` become views that give the rows of the original tables,
//! so published engines read the same network.
use rusqlite::{Connection, Error, Result, Row, params};

const TABLES: &str = "
    CREATE TABLE bike_runs(
      point INTEGER PRIMARY KEY, edges INTEGER NOT NULL, two_way INTEGER NOT NULL,
      way_id INTEGER NOT NULL, attributes INTEGER NOT NULL, stress INTEGER NOT NULL,
      back_attributes INTEGER, back_stress INTEGER
    );
    CREATE TABLE bike_points(point INTEGER PRIMARY KEY, node_id INTEGER NOT NULL, distance_cm INTEGER);";
const DROP_TABLES: &str = "DROP TABLE bike_runs; DROP TABLE bike_points;";

/// `rowid` orders the rows as the original table did, which is the order in
/// which published engines read them.
const EDGES: &str = "
    CREATE VIEW bike_edges(rowid,from_node,to_node,distance_cm,way_id,attributes,stress) AS
      SELECT 2*p.point+d.back,
        CASE d.back WHEN 0 THEN p.node_id ELSE q.node_id END,
        CASE d.back WHEN 0 THEN q.node_id ELSE p.node_id END,
        p.distance_cm, r.way_id,
        CASE d.back WHEN 0 THEN r.attributes ELSE coalesce(r.back_attributes,r.attributes) END,
        CASE d.back WHEN 0 THEN r.stress ELSE coalesce(r.back_stress,r.stress) END
      FROM bike_runs r
        CROSS JOIN bike_points p ON p.point>=r.point AND p.point<r.point+r.edges
        CROSS JOIN bike_points q ON q.point=p.point+1
        CROSS JOIN (SELECT 0 AS back UNION ALL SELECT 1) d ON d.back<=r.two_way;";

/// The walking places move into the table of the nodes, which stays a table.
const NODES: &str = "
    CREATE TABLE bike_nodes_linked(node_id INTEGER PRIMARY KEY, lon_e7 INTEGER NOT NULL, lat_e7 INTEGER NOT NULL, walk_node INTEGER);
    INSERT INTO bike_nodes_linked
      SELECT n.node_id,n.lon_e7,n.lat_e7,w.walk_node
      FROM bike_nodes n LEFT JOIN bike_walk_nodes w ON w.bike_node=n.node_id ORDER BY n.node_id;
    DROP TABLE bike_nodes; DROP TABLE bike_walk_nodes;
    ALTER TABLE bike_nodes_linked RENAME TO bike_nodes;
    CREATE VIEW bike_walk_nodes(bike_node,walk_node) AS
      SELECT node_id,walk_node FROM bike_nodes WHERE walk_node IS NOT NULL;";

/// One directed edge, between nodes as the caller numbers them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edge<N> {
    pub from: N,
    pub to: N,
    pub distance: u32,
    pub way: i64,
    pub attributes: u32,
    /// Zero in a store without traffic stress.
    pub stress: u8,
}

fn has(db: &Connection, kind: &str, name: &str) -> Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type=?1 AND name=?2)",
        [kind, name],
        |row| row.get(0),
    )
}

fn has_column(db: &Connection, table: &str, column: &str) -> Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
        [table, column],
        |row| row.get(0),
    )
}

/// Whether the store keeps its bicycle edges as runs.
pub fn is_compact(db: &Connection) -> Result<bool> {
    Ok(has(db, "view", "bike_edges")? && has(db, "table", "bike_runs")?)
}

fn malformed(detail: &str) -> Error {
    Error::ToSqlConversionFailure(format!("Invalid bicycle runs: {detail}").into())
}

/// What the edges of a run share.
struct Run {
    edges: i64,
    two_way: bool,
    way: i64,
    attributes: u32,
    stress: u8,
    back_attributes: u32,
    back_stress: u8,
}

/// Give `visit` every point of every run: its place in the run, its node and
/// the length of the edge that leaves it.
fn points<E: From<rusqlite::Error>>(
    db: &Connection,
    mut visit: impl FnMut(&Run, i64, i64, Option<u32>) -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
    let mut runs = db.prepare(
        "SELECT point,edges,two_way,way_id,attributes,stress,back_attributes,back_stress FROM bike_runs ORDER BY point",
    )?;
    let mut points =
        db.prepare("SELECT point,node_id,distance_cm FROM bike_points ORDER BY point")?;
    let (mut runs, mut points) = (runs.query([])?, points.query([])?);
    let mut next = 1i64;
    while let Some(row) = runs.next()? {
        let (attributes, stress) = (row.get(4)?, row.get(5)?);
        let run = Run {
            edges: row.get(1)?,
            two_way: row.get(2)?,
            way: row.get(3)?,
            attributes,
            stress,
            back_attributes: row.get::<_, Option<u32>>(6)?.unwrap_or(attributes),
            back_stress: row.get::<_, Option<u8>>(7)?.unwrap_or(stress),
        };
        if row.get::<_, i64>(0)? != next || run.edges < 1 {
            return Err(malformed("a run does not follow the one before it").into());
        }
        for place in 0..=run.edges {
            let point = points
                .next()?
                .ok_or_else(|| malformed("a point is missing"))?;
            let distance = point.get::<_, Option<u32>>(2)?;
            if point.get::<_, i64>(0)? != next || distance.is_some() != (place < run.edges) {
                return Err(malformed("the points do not match their run").into());
            }
            visit(&run, place, point.get(1)?, distance)?;
            next += 1;
        }
    }
    if points.next()?.is_some() {
        return Err(malformed("a point belongs to no run").into());
    }
    Ok(())
}

/// Give `visit` nodes and how many edges leave them there. A node comes up
/// more than once.
pub fn departures<E: From<rusqlite::Error>>(
    db: &Connection,
    mut visit: impl FnMut(i64, u32) -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
    if is_compact(db)? {
        return points(db, |run, place, node, _| {
            let ahead = u32::from(place < run.edges);
            visit(node, ahead + u32::from(run.two_way && place > 0))
        });
    }
    let mut rows = db.prepare("SELECT from_node FROM bike_edges")?;
    let mut rows = rows.query([])?;
    while let Some(row) = rows.next()? {
        visit(row.get(0)?, 1)?;
    }
    Ok(())
}

/// Give `visit` every edge of `bike_edges` in the order of the table. `node`
/// numbers the nodes; a compact store asks it once for each point.
pub fn edges<N: Copy, E: From<rusqlite::Error>>(
    db: &Connection,
    mut node: impl FnMut(i64) -> std::result::Result<N, E>,
    mut visit: impl FnMut(Edge<N>) -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
    if is_compact(db)? {
        return run_edges(db, node, visit);
    }
    // Sorting every edge would spill to temporary files. The rows come in
    // their own order.
    let stress = if has_column(db, "bike_edges", "stress")? {
        "stress"
    } else {
        "0"
    };
    let mut rows = db.prepare(&format!(
        "SELECT from_node,to_node,distance_cm,way_id,attributes,{stress} FROM bike_edges ORDER BY rowid"
    ))?;
    let mut rows = rows.query([])?;
    while let Some(row) = rows.next()? {
        let edge = edge(row)?;
        visit(Edge {
            from: node(edge.from)?,
            to: node(edge.to)?,
            distance: edge.distance,
            way: edge.way,
            attributes: edge.attributes,
            stress: edge.stress,
        })?;
    }
    Ok(())
}

fn run_edges<N: Copy, E: From<rusqlite::Error>>(
    db: &Connection,
    mut node: impl FnMut(i64) -> std::result::Result<N, E>,
    mut visit: impl FnMut(Edge<N>) -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
    let mut last = None;
    points(db, |run, _, id, distance| {
        let to = node(id)?;
        // The point before is of the same run: a run's last point has no
        // distance.
        if let Some((from, distance)) = last {
            visit(Edge {
                from,
                to,
                distance,
                way: run.way,
                attributes: run.attributes,
                stress: run.stress,
            })?;
            if run.two_way {
                visit(Edge {
                    from: to,
                    to: from,
                    distance,
                    way: run.way,
                    attributes: run.back_attributes,
                    stress: run.back_stress,
                })?;
            }
        }
        last = distance.map(|distance| (to, distance));
        Ok(())
    })
}

/// A run being written: the edges so far continue one another.
struct Stretch {
    /// Its first point and how many edges follow.
    point: i64,
    count: i64,
    last: i64,
    forward: Edge<i64>,
    back: Option<Edge<i64>>,
}

/// Keep the bicycle tables compactly, inside the caller's transaction. False
/// for a store without them, one that is compact already, or one whose rows
/// the compact tables would not give back exactly: it keeps its tables.
pub fn compact(db: &Connection) -> Result<bool> {
    let prepared = has(db, "table", "bike_edges")? && has(db, "table", "bike_nodes")?;
    if !prepared || !has_column(db, "bike_edges", "stress")? {
        return Ok(false);
    }
    db.execute_batch(TABLES)?;
    match write(db).and_then(|()| gives_back(db)) {
        Ok(true) => {}
        // A value no bicycle network has.
        Ok(false)
        | Err(
            Error::IntegralValueOutOfRange(..)
            | Error::InvalidColumnType(..)
            | Error::FromSqlConversionFailure(..),
        ) => {
            db.execute_batch(DROP_TABLES)?;
            return Ok(false);
        }
        Err(error) => return Err(error),
    }
    // Its indexes go with it.
    db.execute_batch("DROP TABLE bike_edges;")?;
    db.execute_batch(EDGES)?;
    if has(db, "table", "bike_walk_nodes")? && walk_links_name_nodes(db)? {
        db.execute_batch(NODES)?;
    }
    Ok(true)
}

fn walk_links_name_nodes(db: &Connection) -> Result<bool> {
    db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM bike_walk_nodes w LEFT JOIN bike_nodes n ON n.node_id=w.bike_node WHERE n.node_id IS NULL)",
        [],
        |row| row.get(0),
    )
}

/// The original table's rows as they are, without converting a value.
const ORIGINAL: &str =
    "SELECT from_node,to_node,distance_cm,way_id,attributes,stress FROM bike_edges ORDER BY rowid";

fn edge(row: &Row<'_>) -> Result<Edge<i64>> {
    Ok(Edge {
        from: row.get(0)?,
        to: row.get(1)?,
        distance: row.get(2)?,
        way: row.get(3)?,
        attributes: row.get(4)?,
        stress: row.get(5)?,
    })
}

/// Whether `back` is `edge` the other way.
fn returns(edge: &Edge<i64>, back: &Edge<i64>) -> bool {
    (back.from, back.to, back.distance, back.way) == (edge.to, edge.from, edge.distance, edge.way)
}

fn write(db: &Connection) -> Result<()> {
    let mut original = db.prepare(ORIGINAL)?;
    let mut original = original.query([])?;
    let mut add_run = db.prepare("INSERT INTO bike_runs VALUES(?,?,?,?,?,?,?,?)")?;
    let mut add_point = db.prepare("INSERT INTO bike_points VALUES(?,?,?)")?;
    let mut close = |run: &Stretch| -> Result<()> {
        add_run.execute(params![
            run.point,
            run.count,
            run.back.is_some(),
            run.forward.way,
            run.forward.attributes,
            run.forward.stress,
            run.back
                .map(|e| e.attributes)
                .filter(|&a| a != run.forward.attributes),
            run.back
                .map(|e| e.stress)
                .filter(|&s| s != run.forward.stress),
        ])?;
        Ok(())
    };
    let alike = |a: &Edge<i64>, b: &Edge<i64>| {
        (a.way, a.attributes, a.stress) == (b.way, b.attributes, b.stress)
    };
    let mut point = 1i64;
    let mut run: Option<Stretch> = None;
    let mut read = || original.next()?.map(edge).transpose();
    let mut held = read()?;
    while let Some(forward) = held {
        let mut back = read()?;
        held = None;
        if back.as_ref().is_some_and(|back| !returns(&forward, back)) {
            held = back.take();
        } else if back.is_some() {
            held = read()?;
        }
        let follows = run.as_ref().is_some_and(|run| {
            run.last == forward.from
                && alike(&run.forward, &forward)
                && match (&run.back, &back) {
                    (Some(a), Some(b)) => alike(a, b),
                    (None, None) => true,
                    _ => false,
                }
        });
        if !follows {
            if let Some(run) = run.take() {
                add_point.execute(params![point, run.last, None::<u32>])?;
                point += 1;
                close(&run)?;
            }
        }
        add_point.execute(params![point, forward.from, forward.distance])?;
        let run = run.get_or_insert(Stretch {
            point,
            count: 0,
            last: forward.from,
            forward,
            back,
        });
        point += 1;
        run.count += 1;
        run.last = forward.to;
    }
    if let Some(run) = run {
        add_point.execute(params![point, run.last, None::<u32>])?;
        close(&run)?;
    }
    Ok(())
}

/// Whether the runs give every edge of the original table, in its order.
fn gives_back(db: &Connection) -> Result<bool> {
    let mut original = db.prepare(ORIGINAL)?;
    let mut original = original.query([])?;
    let mut equal = true;
    run_edges(db, Ok::<_, Error>, |given| {
        equal &= original.next()?.map(edge).transpose()? == Some(given);
        Ok(())
    })?;
    Ok(equal && original.next()?.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SELECT: &str = "SELECT from_node,to_node,distance_cm,way_id,attributes,stress FROM bike_edges ORDER BY rowid";

    fn store(edges: &[[i64; 6]]) -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE bike_nodes(node_id INTEGER PRIMARY KEY, lon_e7 INTEGER NOT NULL, lat_e7 INTEGER NOT NULL);
             CREATE TABLE bike_edges(from_node INTEGER NOT NULL, to_node INTEGER NOT NULL, distance_cm INTEGER NOT NULL, way_id INTEGER NOT NULL, attributes INTEGER NOT NULL, stress INTEGER NOT NULL);
             CREATE INDEX bike_edges_from ON bike_edges(from_node);
             CREATE TABLE bike_walk_nodes(bike_node INTEGER PRIMARY KEY, walk_node INTEGER NOT NULL);",
        )
        .unwrap();
        for e in edges {
            for node in &e[..2] {
                db.execute(
                    "INSERT OR IGNORE INTO bike_nodes VALUES(?1,?1*10,-?1)",
                    [node],
                )
                .unwrap();
            }
            db.execute("INSERT INTO bike_edges VALUES(?,?,?,?,?,?)", *e)
                .unwrap();
        }
        db.execute_batch("INSERT INTO bike_walk_nodes SELECT node_id,node_id+7 FROM bike_nodes WHERE node_id%3!=0;")
            .unwrap();
        db
    }

    fn rows(db: &Connection, sql: &str) -> Vec<Vec<Option<i64>>> {
        let mut statement = db.prepare(sql).unwrap();
        let columns = statement.column_count();
        statement
            .query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
            .unwrap()
            .collect::<Result<_>>()
            .unwrap()
    }

    fn read(db: &Connection) -> (Vec<Edge<i64>>, std::collections::BTreeMap<i64, u32>) {
        let (mut all, mut leaving) = (Vec::new(), std::collections::BTreeMap::new());
        edges(db, Ok::<_, Error>, |edge| {
            all.push(edge);
            Ok(())
        })
        .unwrap();
        departures(db, |node, count| {
            *leaving.entry(node).or_default() += count;
            Ok::<_, Error>(())
        })
        .unwrap();
        leaving.retain(|_, count| *count != 0);
        (all, leaving)
    }

    /// Published engines read the views, this one the tables behind them.
    fn same_after(edges: &[[i64; 6]]) -> Connection {
        let db = store(edges);
        let nodes = "SELECT node_id,lon_e7,lat_e7 FROM bike_nodes ORDER BY node_id";
        let links = "SELECT bike_node,walk_node FROM bike_walk_nodes ORDER BY bike_node";
        let before = (
            rows(&db, SELECT),
            rows(&db, nodes),
            rows(&db, links),
            read(&db),
        );
        assert!(compact(&db).unwrap());
        assert!(is_compact(&db).unwrap() && !compact(&db).unwrap());
        assert_eq!(
            before,
            (
                rows(&db, SELECT),
                rows(&db, nodes),
                rows(&db, links),
                read(&db)
            )
        );
        db
    }

    fn count(db: &Connection, table: &str) -> i64 {
        db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn a_street_ridden_both_ways_is_one_run() {
        let db = same_after(&[
            [1, 2, 500, 9, 7, 2],
            [2, 1, 500, 9, 7, 2],
            [2, 4, 300, 9, 7, 2],
            [4, 2, 300, 9, 7, 2],
        ]);
        assert_eq!((count(&db, "bike_runs"), count(&db, "bike_points")), (1, 3));
        // A slope differs by direction and still keeps its run.
        let db = same_after(&[
            [1, 2, 500, 9, 7, 2],
            [2, 1, 500, 9, 5, 10],
            [2, 4, 300, 9, 7, 2],
            [4, 2, 300, 9, 5, 10],
        ]);
        assert_eq!(count(&db, "bike_runs"), 1);
    }

    #[test]
    fn every_order_of_edges_is_given_back() {
        same_after(&[]);
        // A loop, a repeated edge, an edge back of another length, and a way
        // that changes its direction and attributes.
        same_after(&[
            [5, 5, 10, 1, 1, 1],
            [5, 5, 10, 1, 1, 1],
            [5, 6, 10, 1, 1, 1],
            [5, 6, 10, 1, 1, 1],
            [6, 5, 11, 1, 1, 1],
            [5, 6, 11, 2, 1, 1],
            [6, 7, 12, 2, 1, 1],
            [7, 6, 12, 2, 3, 1],
            [7, 8, 12, 2, 1, 1],
            [8, 7, 12, 2, 1, 1],
            [14_368_615_732, 8, 4_294_967_295, 2, 8_388_607, 15],
        ]);
        let mut seed = 0x2545_f491u32;
        let mut next = |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            i64::from(seed % n)
        };
        for _ in 0..300 {
            let edges: Vec<_> = (0..next(30))
                .map(|_| {
                    [
                        1 + next(4),
                        1 + next(4),
                        1 + next(2),
                        next(2),
                        next(2),
                        1 + next(2),
                    ]
                })
                .collect();
            same_after(&edges);
        }
    }

    #[test]
    fn a_store_it_cannot_give_back_keeps_its_tables() {
        for row in [
            [1, 2, -5, 9, 7, 2],
            [1, 2, 4_294_967_296, 9, 7, 2],
            [1, 2, 5, 9, -1, 2],
            [1, 2, 5, 9, 7, 256],
        ] {
            let db = store(&[[1, 2, 5, 9, 7, 2], row]);
            let before = rows(&db, SELECT);
            assert!(!compact(&db).unwrap() && !is_compact(&db).unwrap());
            assert_eq!(rows(&db, SELECT), before);
            assert!(!has(&db, "table", "bike_runs").unwrap());
        }
        // A City without bicycles, or from before traffic stress.
        let db = Connection::open_in_memory().unwrap();
        assert!(!compact(&db).unwrap());
        let db = store(&[[1, 2, 5, 9, 7, 2]]);
        db.execute_batch("ALTER TABLE bike_edges DROP COLUMN stress;")
            .unwrap();
        assert!(!compact(&db).unwrap());
        assert_eq!(read(&db).0[0].stress, 0);
    }

    #[test]
    fn damaged_runs_are_refused() {
        for damage in [
            "DELETE FROM bike_points WHERE point=2",
            "DELETE FROM bike_points WHERE point=4",
            "INSERT INTO bike_points VALUES(9,1,NULL)",
            "UPDATE bike_points SET distance_cm=NULL WHERE point=1",
            "UPDATE bike_points SET distance_cm=5 WHERE point=2",
            "UPDATE bike_runs SET edges=2 WHERE point=1",
            "UPDATE bike_runs SET edges=0 WHERE point=1",
            "DELETE FROM bike_runs WHERE point=1",
        ] {
            let db = store(&[[1, 2, 5, 9, 7, 2], [4, 5, 5, 8, 7, 2]]);
            assert!(compact(&db).unwrap());
            db.execute_batch(damage).unwrap();
            let result = edges(&db, Ok::<_, Error>, |_| Ok(()));
            assert!(result.is_err(), "{damage}");
            assert!(
                departures(&db, |_, _| Ok::<_, Error>(())).is_err(),
                "{damage}"
            );
        }
    }
}
