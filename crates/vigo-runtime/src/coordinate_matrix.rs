//! Directed street-matrix execution over the shared pedestrian CCH.
use super::*;

#[cfg_attr(feature = "node", napi)]
impl CoordinateKernel {
    /// CCH query shares one destination frontier across every source row and
    /// returns scalar distances only; path geometry remains an explicit
    /// point-query concern.
    #[cfg_attr(feature = "node", napi)]
    pub fn route_street_matrix(
        &mut self,
        input: StreetMatrixInput,
    ) -> napi::Result<StreetMatrixResult> {
        self.street_matrix(input)
    }
}

/// The street access of each endpoint on one side of a matrix.
struct MatrixEndpoints {
    snaps: Vec<Vec<Snap>>,
    /// A private terminal frontier replaces the public snaps above.
    attachments: Vec<Option<Arc<TerminalAttachment>>>,
    /// The anonymous projection onto one street segment, when there is one.
    edges: Vec<Option<edge_attachment::EdgeAttachment>>,
}

/// Endpoints resolved per task on the endpoint pool. Each is independent.
const MATRIX_ENDPOINTS_PER_TASK: usize = 256;
/// Walking paths searched per task. Each task prepares its destination once.
#[cfg(feature = "standalone")]
const MATRIX_PATHS_PER_TASK: usize = 64;

impl CoordinateKernel {
    pub(crate) fn street_matrix(
        &mut self,
        input: StreetMatrixInput,
    ) -> napi::Result<StreetMatrixResult> {
        Ok(self.resolved_street_matrix(&input)?.0)
    }

    /// The matrix and the walking path of each cell it reaches, row-major:
    /// for each, coordinates from the origin to the destination, both
    /// included, at most `maximum_points` along the street. A cell's path is
    /// the one its distance measures: the street path between the nearest
    /// pair of attachments, searched once per origin against a destination
    /// prepared once, through any private terminal path at either end. Cells
    /// that one private area, one segment or one coordinate may join
    /// directly take the point query's path.
    #[cfg(feature = "standalone")]
    pub(crate) fn street_matrix_paths(
        &mut self,
        input: StreetMatrixInput,
        maximum_points: u32,
    ) -> napi::Result<(StreetMatrixResult, Vec<Option<Vec<f64>>>)> {
        let (result, origins, destinations) = self.resolved_street_matrix(&input)?;
        let origin_count = origins.snaps.len();
        let destination_count = destinations.snaps.len();
        let point = |coordinates: &[f64], index: usize| {
            [coordinates[index * 2], coordinates[index * 2 + 1]]
        };
        // Each destination column is one group of tasks; its reached rows
        // are split so that every task prepares that destination once.
        let mut tasks = Vec::new();
        let mut point_queries = Vec::new();
        for destination in 0..destination_count {
            let mut rows = Vec::new();
            for origin in 0..origin_count {
                let cell = origin * destination_count + destination;
                if !result.distances_m[cell].is_finite() {
                    continue;
                }
                let along_one_segment = edge_attachment::distance(
                    &self.snapshot,
                    origins.edges[origin],
                    destinations.edges[destination],
                )?
                .is_some();
                let within_one_area = origins.attachments[origin]
                    .as_ref()
                    .zip(destinations.attachments[destination].as_ref())
                    .is_some_and(|(a, b)| a.direct_to(b).is_some());
                if along_one_segment
                    || within_one_area
                    || point(&input.origin_coordinates, origin)
                        == point(&input.destination_coordinates, destination)
                {
                    point_queries.push(cell);
                } else {
                    rows.push(origin);
                }
            }
            tasks.extend(
                rows.chunks(MATRIX_PATHS_PER_TASK)
                    .map(|rows| (destination, rows.to_vec())),
            );
        }
        let Some(index) = self.street_cch.as_mut() else {
            return Err(Error::from_reason(
                "Rust street matrix routing requires a loaded current CCH index.",
            ));
        };
        index.prepare_path_query();
        let order = index
            .path_query
            .as_ref()
            .expect("street CCH path query was prepared")
            .order();
        let view = index.structure.view();
        let metric = index.metric.view();
        let limit = cch_distance_units(input.maximum_distance_m);
        let seeds = |snaps: &[Snap]| {
            snaps
                .iter()
                .map(|snap| (snap.node, cch_distance_units(snap.distance_m)))
                .collect::<Vec<_>>()
        };
        let snapshot = &*self.snapshot;
        let terminal_access = self.terminal_access.as_deref();
        let searched = map_on_endpoint_pool(&tasks, |(destination, rows)| {
            let mut query = cch::PathQuery::with_order(&view, &order);
            let destination_snaps = &destinations.snaps[*destination];
            let destination_point = point(&input.destination_coordinates, *destination);
            query.prepare_targets(&metric, &seeds(destination_snaps), limit);
            rows.iter()
                .map(|&origin| {
                    let origin_snaps = &origins.snaps[origin];
                    let Some((_, mut nodes)) =
                        query.path_to_prepared_targets(&metric, &seeds(origin_snaps), limit)
                    else {
                        return Ok(None);
                    };
                    // A private terminal path joins each attached end to the
                    // public boundary its snap stands for.
                    if let Some(access) = &origins.attachments[origin] {
                        nodes = access.extend_path(nodes, false);
                    }
                    if let Some(access) = &destinations.attachments[*destination] {
                        nodes = access.extend_path(nodes, true);
                    }
                    let mut coordinates = flatten_access_path(
                        snapshot,
                        terminal_access,
                        &nodes,
                        maximum_points.max(2) as usize,
                    )?;
                    // As a point query's path: each end's partial segment
                    // and its coordinate.
                    for (snaps, point, reverse) in [
                        (
                            origin_snaps,
                            point(&input.origin_coordinates, origin),
                            false,
                        ),
                        (destination_snaps, destination_point, true),
                    ] {
                        edge_attachment::include_endpoint_geometry(
                            snapshot,
                            &mut coordinates,
                            snaps,
                            point,
                            reverse,
                            true,
                        )?;
                    }
                    Ok(Some(coordinates))
                })
                .collect::<napi::Result<Vec<_>>>()
        });
        let mut paths = vec![None; origin_count * destination_count];
        for ((destination, rows), found) in tasks.iter().zip(searched) {
            for (&origin, path) in rows.iter().zip(found?) {
                paths[origin * destination_count + destination] = path;
            }
        }
        // The few cells reached without the shared search answer as Route.
        let inputs = point_queries
            .iter()
            .map(|&cell| {
                let [origin_lon, origin_lat] =
                    point(&input.origin_coordinates, cell / destination_count);
                let [destination_lon, destination_lat] =
                    point(&input.destination_coordinates, cell % destination_count);
                StreetPathInput {
                    origin_lon,
                    origin_lat,
                    destination_lon,
                    destination_lat,
                    maximum_distance_m: input.maximum_distance_m,
                    maximum_points,
                }
            })
            .collect::<Vec<_>>();
        for ((&cell, input), path) in point_queries
            .iter()
            .zip(&inputs)
            .zip(self.route_paths(&inputs))
        {
            let path = match path {
                Some(path) => path,
                // Search again to report the error.
                None => self.route_path(StreetPathInput { ..*input })?,
            };
            paths[cell] = path.found.then_some(path.coordinates);
        }
        Ok((result, paths))
    }

    /// Each coordinate's street access: from the endpoint cache when an
    /// earlier query left one, else attached here on the endpoint pool.
    fn matrix_endpoints(
        &self,
        coordinates: &[[f64; 2]],
        maximum_distance_m: f64,
        disable_cache: bool,
        reverse: bool,
    ) -> napi::Result<MatrixEndpoints> {
        let cache = if reverse {
            &self.destination_cache
        } else {
            &self.origin_cache
        };
        let snapshot = &*self.snapshot;
        let terminal_access = self.terminal_access.as_deref();
        let profile = self.profile.as_ref();
        let reciprocal_edge_flags = snapshot.reciprocal_edge_flags();
        let resolve = |pair: &[f64; 2]| -> napi::Result<_> {
            let key = EndpointCacheKey::new(pair[0], pair[1], maximum_distance_m);
            let (snaps, attachment) = if !disable_cache
                && let Some(frontier) = cache.get(&key)
                && (!frontier.source_snaps.is_empty() || frontier.terminal_attachment.is_some())
            {
                (
                    frontier.source_snaps.clone(),
                    frontier.terminal_attachment.clone(),
                )
            } else {
                terminal_endpoint_snaps(
                    snapshot,
                    terminal_access,
                    profile,
                    snaps_for_coordinate(snapshot, reciprocal_edge_flags, pair[0], pair[1])?,
                    pair[0],
                    pair[1],
                    maximum_distance_m,
                    reverse,
                )?
            };
            let edge = if attachment.is_none() {
                edge_attachment::from_snaps(snapshot, &snaps, *pair)?
            } else {
                None
            };
            Ok((snaps, attachment, edge))
        };
        let chunks = coordinates
            .chunks(MATRIX_ENDPOINTS_PER_TASK)
            .collect::<Vec<_>>();
        let mut endpoints = MatrixEndpoints {
            snaps: Vec::with_capacity(coordinates.len()),
            attachments: Vec::with_capacity(coordinates.len()),
            edges: Vec::with_capacity(coordinates.len()),
        };
        for chunk in map_on_endpoint_pool(&chunks, |chunk| {
            chunk.iter().map(resolve).collect::<napi::Result<Vec<_>>>()
        }) {
            for (snaps, attachment, edge) in chunk? {
                endpoints.snaps.push(snaps);
                endpoints.attachments.push(attachment);
                endpoints.edges.push(edge);
            }
        }
        Ok(endpoints)
    }

    fn resolved_street_matrix(
        &mut self,
        input: &StreetMatrixInput,
    ) -> napi::Result<(StreetMatrixResult, MatrixEndpoints, MatrixEndpoints)> {
        let (origin_coordinate_pairs, origin_remainder) = input.origin_coordinates.as_chunks::<2>();
        let (destination_coordinate_pairs, destination_remainder) =
            input.destination_coordinates.as_chunks::<2>();
        let origin_count = origin_coordinate_pairs.len();
        let destination_count = destination_coordinate_pairs.len();
        if !origin_remainder.is_empty()
            || !destination_remainder.is_empty()
            || origin_count == 0
            || destination_count == 0
        {
            return Err(Error::from_reason(
                "Street matrix coordinates must contain non-empty longitude/latitude pairs.",
            ));
        }
        if origin_count.saturating_mul(destination_count) > MAXIMUM_MATRIX_PAIRS {
            return Err(Error::from_reason(
                "Street matrices are limited to 100,000 pairs.",
            ));
        }
        if input
            .origin_coordinates
            .iter()
            .chain(input.destination_coordinates.iter())
            .any(|coordinate| !coordinate.is_finite())
            || !input.maximum_distance_m.is_finite()
            || input.maximum_distance_m <= 0.0
        {
            return Err(Error::from_reason(
                "Street matrix coordinates or distance bound are inconsistent.",
            ));
        }

        let started = Instant::now();
        let disable_cache = input.disable_cache.unwrap_or(false);
        let origins = self.matrix_endpoints(
            origin_coordinate_pairs,
            input.maximum_distance_m,
            disable_cache,
            false,
        )?;
        let destinations = self.matrix_endpoints(
            destination_coordinate_pairs,
            input.maximum_distance_m,
            disable_cache,
            true,
        )?;
        let reverse = origin_count > destination_count;
        let (target_coordinates, target_snaps, source_snaps) = if reverse {
            (
                &input.origin_coordinates,
                &origins.snaps,
                &destinations.snaps,
            )
        } else {
            (
                &input.destination_coordinates,
                &destinations.snaps,
                &origins.snaps,
            )
        };
        let targets = cch_coordinate_targets_from_snap_sets(target_coordinates, target_snaps);
        let mut distances_m = vec![f64::INFINITY; origin_count * destination_count];
        let mut ready_pairs = 0_u32;
        let source_candidates = origins.snaps.iter().fold(0_u32, |count, snaps| {
            count.saturating_add(snaps.len() as u32)
        });
        let destination_candidates = destinations.snaps.iter().fold(0_u32, |count, snaps| {
            count.saturating_add(snaps.len() as u32)
        });

        let Some(index) = self.street_cch.as_mut() else {
            return Err(Error::from_reason(
                "Rust street matrix routing requires a loaded current CCH index.",
            ));
        };
        let buckets = coordinate_matrix_buckets(
            index,
            &targets,
            source_snaps.len(),
            input.maximum_distance_m,
            reverse,
        )?;
        for (source, source_snap_set) in source_snaps.iter().enumerate() {
            let sources = source_snap_set
                .iter()
                .map(|snap| (snap.node, cch_distance_units(snap.distance_m)))
                .collect::<Vec<_>>();
            let row = cch_distances_to_coordinate_targets(
                index,
                &sources,
                &targets,
                input.maximum_distance_m,
                buckets.as_ref(),
                reverse,
            );
            for (target, distance) in row.iter().copied().enumerate() {
                let (origin, destination) = if reverse {
                    (target, source)
                } else {
                    (source, target)
                };
                let private_distance = origins.attachments[origin]
                    .as_ref()
                    .and_then(|a| {
                        destinations.attachments[destination]
                            .as_ref()
                            .and_then(|b| a.direct_to(b))
                    })
                    .map_or(f64::INFINITY, |(d, _)| d);
                let distance = if private_distance <= input.maximum_distance_m {
                    distance.min(private_distance)
                } else {
                    distance
                };
                let distance = edge_attachment::distance(
                    &self.snapshot,
                    origins.edges[origin],
                    destinations.edges[destination],
                )?
                .filter(|d| *d <= input.maximum_distance_m)
                .map_or(distance, |d| d.min(distance));
                let matrix_index = origin * destination_count + destination;
                if input.origin_coordinates[origin * 2..origin * 2 + 2]
                    == input.destination_coordinates[destination * 2..destination * 2 + 2]
                {
                    distances_m[matrix_index] = 0.0;
                    ready_pairs = ready_pairs.saturating_add(1);
                } else if distance.is_finite() {
                    distances_m[matrix_index] = distance;
                    ready_pairs = ready_pairs.saturating_add(1);
                }
            }
        }

        Ok((
            StreetMatrixResult {
                distances_m,
                ready_pairs,
                // Kept in the native schema; only the removed fused coordinate
                // Matrix supplied endpoint attachments.
                reused_endpoint_snaps: 0,
                source_candidates,
                destination_candidates,
                query_ns: started.elapsed().as_nanos() as f64,
                cch_accelerated: true,
                algorithm: "rust_cch_coordinate_distance_matrix_v1".to_owned(),
            },
            origins,
            destinations,
        ))
    }
}
