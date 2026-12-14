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

impl CoordinateKernel {
    pub(crate) fn street_matrix(
        &mut self,
        input: StreetMatrixInput,
    ) -> napi::Result<StreetMatrixResult> {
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
        let (origin_access, destination_access) = {
            let reciprocal_edge_flags = self.snapshot.reciprocal_edge_flags();
            let origin_access = origin_coordinate_pairs
                .iter()
                .map(|pair| {
                    let key = EndpointCacheKey::new(pair[0], pair[1], input.maximum_distance_m);
                    if !input.disable_cache.unwrap_or(false)
                        && let Some(frontier) = self.origin_cache.get(&key)
                        && (!frontier.source_snaps.is_empty()
                            || frontier.terminal_attachment.is_some())
                    {
                        return Ok((
                            frontier.source_snaps.clone(),
                            frontier.terminal_attachment.clone(),
                        ));
                    }
                    terminal_endpoint_snaps(
                        &self.snapshot,
                        self.terminal_access.as_deref(),
                        self.profile.as_ref(),
                        snaps_for_coordinate(
                            &self.snapshot,
                            reciprocal_edge_flags,
                            pair[0],
                            pair[1],
                        )?,
                        pair[0],
                        pair[1],
                        input.maximum_distance_m,
                        false,
                    )
                })
                .collect::<napi::Result<Vec<_>>>()?;
            let destination_access = destination_coordinate_pairs
                .iter()
                .map(|pair| {
                    let key = EndpointCacheKey::new(pair[0], pair[1], input.maximum_distance_m);
                    if !input.disable_cache.unwrap_or(false)
                        && let Some(frontier) = self.destination_cache.get(&key)
                        && (!frontier.source_snaps.is_empty()
                            || frontier.terminal_attachment.is_some())
                    {
                        return Ok((
                            frontier.source_snaps.clone(),
                            frontier.terminal_attachment.clone(),
                        ));
                    }
                    terminal_endpoint_snaps(
                        &self.snapshot,
                        self.terminal_access.as_deref(),
                        self.profile.as_ref(),
                        snaps_for_coordinate(
                            &self.snapshot,
                            reciprocal_edge_flags,
                            pair[0],
                            pair[1],
                        )?,
                        pair[0],
                        pair[1],
                        input.maximum_distance_m,
                        true,
                    )
                })
                .collect::<napi::Result<Vec<_>>>()?;
            (origin_access, destination_access)
        };
        let (origin_snaps, origin_attachments): (Vec<_>, Vec<_>) =
            origin_access.into_iter().unzip();
        let (destination_snaps, destination_attachments): (Vec<_>, Vec<_>) =
            destination_access.into_iter().unzip();
        let origin_edges = origin_snaps
            .iter()
            .zip(origin_coordinate_pairs)
            .zip(&origin_attachments)
            .map(|((snaps, point), private)| {
                if private.is_none() {
                    edge_attachment::from_snaps(&self.snapshot, snaps, *point)
                } else {
                    Ok(None)
                }
            })
            .collect::<napi::Result<Vec<_>>>()?;
        let destination_edges = destination_snaps
            .iter()
            .zip(destination_coordinate_pairs)
            .zip(&destination_attachments)
            .map(|((snaps, point), private)| {
                if private.is_none() {
                    edge_attachment::from_snaps(&self.snapshot, snaps, *point)
                } else {
                    Ok(None)
                }
            })
            .collect::<napi::Result<Vec<_>>>()?;
        let reverse = origin_count > destination_count;
        let (target_coordinates, target_snaps, source_snaps) = if reverse {
            (&input.origin_coordinates, &origin_snaps, &destination_snaps)
        } else {
            (
                &input.destination_coordinates,
                &destination_snaps,
                &origin_snaps,
            )
        };
        let targets = cch_coordinate_targets_from_snap_sets(target_coordinates, target_snaps);
        let mut distances_m = vec![f64::INFINITY; origin_count * destination_count];
        let mut ready_pairs = 0_u32;
        let source_candidates = origin_snaps.iter().fold(0_u32, |count, snaps| {
            count.saturating_add(snaps.len() as u32)
        });
        let destination_candidates = destination_snaps.iter().fold(0_u32, |count, snaps| {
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
                let private_distance = origin_attachments[origin]
                    .as_ref()
                    .and_then(|a| {
                        destination_attachments[destination]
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
                    origin_edges[origin],
                    destination_edges[destination],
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

        Ok(StreetMatrixResult {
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
        })
    }
}
