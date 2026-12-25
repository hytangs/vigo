use super::*;

impl TimetableKernel {
    pub fn diagnostics(&self) -> TimetableKernelDiagnostics {
        let source_array_bytes = self.source_bytes();
        let native_index_bytes = self.departure_events.capacity()
            * std::mem::size_of::<DepartureEvent>()
            + self.lines.as_ref().map_or(0, |lines| lines.byte_length())
            + self.departure_offset.capacity() * std::mem::size_of::<u32>()
            + self.transfer_edges.capacity() * std::mem::size_of::<TransferEdge>()
            + self.transfer_offset.capacity() * std::mem::size_of::<u32>()
            + self.scan_events.capacity() * std::mem::size_of::<ScanEvent>()
            + self.scan_times.capacity() * std::mem::size_of::<u32>()
            + self.scan_time_offsets.capacity() * std::mem::size_of::<u32>()
            + self.scan_time_needs_closure.capacity() * std::mem::size_of::<bool>()
            + self.scan_arrivals.capacity() * std::mem::size_of::<ScanArrival>()
            + self.run_start.capacity() * std::mem::size_of::<u32>()
            + self.run_end.capacity() * std::mem::size_of::<u32>()
            + self.reverse_transfer_offset.capacity() * std::mem::size_of::<u32>()
            + self.reverse_transfer_edges.capacity() * std::mem::size_of::<TransferEdge>()
            + self.exit_event_offset.capacity() * std::mem::size_of::<u32>()
            + self.exit_events.capacity() * std::mem::size_of::<ExitEvent>();
        let array_bytes = source_array_bytes + native_index_bytes;
        TimetableKernelDiagnostics {
            stop_count: self.stop_count as u32,
            state_count: (self.stop_count * STATE_STRIDE) as u32,
            segment_count: self.calls.len() as u32,
            trip_count: self.trip_start.len().saturating_sub(1) as u32,
            run_count: self.run_count as u32,
            transfer_count: self.transfer_edges.len() as u32,
            transfer_board_slack_seconds: f64::from(self.minimum_transfer_buffer_seconds),
            workspace_bytes: self.query.byte_length() as f64,
            source_array_bytes: source_array_bytes as f64,
            native_index_bytes: native_index_bytes as f64,
            array_bytes: array_bytes as f64,
            zero_copy_arrays: false,
            algorithm: "exact_connection_scan_no_heuristic".to_owned(),
        }
    }
}
