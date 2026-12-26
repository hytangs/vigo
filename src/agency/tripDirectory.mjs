/**
 * The trips of a timetable, read when asked for. A City has a hundred thousand
 * and more; a view needs a line's, or those a realtime feed names. `get`, `has`
 * and `named` answer like maps of all of them, and trips keep the order of the
 * store.
 */
export function tripDirectory(db) {
  const one = db.prepare('SELECT * FROM trips WHERE trip_id=?')
  const known = new Map()
  let prefixes
  const get = (id) => {
    if (!known.has(id)) known.set(id, one.get(id))
    return known.get(id)
  }
  return {
    byId: { get, has: (id) => get(id) !== undefined },
    /** Trips whose identifier, less the feeds it is scoped by, is `raw`. */
    byRawId: { get(raw) {
      // What precedes the last separator of an identifier, separator included.
      prefixes ??= db.prepare("SELECT DISTINCT rtrim(trip_id, replace(trip_id, char(31), '')) AS prefix FROM trips").all().map((row) => row.prefix)
      const trips = prefixes.map((prefix) => get(prefix + raw)).filter(Boolean)
      return trips.length ? trips : undefined
    } },
    ofRoute: (routeId) => db.prepare('SELECT * FROM trips WHERE route_id=? ORDER BY rowid').all(routeId),
    ofService: (serviceId) => db.prepare('SELECT * FROM trips WHERE service_id=?').all(serviceId),
    /** Feeds the trips come from, '' for a store of one feed. */
    scopes: () => db.prepare(`SELECT CASE WHEN instr(trip_id, char(31)) THEN substr(trip_id, 1, instr(trip_id, char(31)) - 1) ELSE '' END AS scope
      FROM trips GROUP BY 1 ORDER BY MIN(rowid)`).all().map((row) => row.scope),
    /** How many trips each line has on these services: `{ route_id, trips }`. */
    counts: (services) => db.prepare('SELECT route_id, COUNT(*) AS trips FROM trips WHERE service_id IN (SELECT value FROM json_each(?)) GROUP BY route_id')
      .all(JSON.stringify([...services])),
  }
}
