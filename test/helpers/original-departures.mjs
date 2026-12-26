import { compactDepartures } from '../../src/server/gtfs/departures.mjs'

/** Give an imported store the departure table of the original layout, for checks that edit it. */
export function originalDepartures(db) {
  if (compactDepartures(db)) db.exec(`
    CREATE TEMP TABLE original_departures AS SELECT * FROM connections;
    DROP VIEW connections;
    DROP TABLE connection_patterns; DROP TABLE connection_calls; DROP TABLE connection_times; DROP TABLE connection_trips;
    CREATE TABLE connections(departure INTEGER NOT NULL, arrival INTEGER NOT NULL, trip_id TEXT NOT NULL, route_id TEXT NOT NULL,
      service_id TEXT NOT NULL, direction_id TEXT, from_stop_id TEXT NOT NULL, to_stop_id TEXT NOT NULL, stop_sequence INTEGER NOT NULL,
      PRIMARY KEY(trip_id, stop_sequence)) WITHOUT ROWID;
    INSERT INTO connections SELECT * FROM original_departures;
    DROP TABLE original_departures;`)
  return db
}
