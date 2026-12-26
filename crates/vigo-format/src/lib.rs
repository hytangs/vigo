//! Prepared City I/O. Routing algorithms live in vigo-route.
pub mod timetable;
pub use timetable::*;

pub mod bicycle;
pub mod departures;

mod error;
pub mod snapshot;
pub use error::{FormatError, FormatErrorCode, FormatResult};
pub use snapshot::Snapshot;

mod sqlite;
pub use sqlite::open_reader;

pub mod snapshot_writer;
pub use snapshot_writer::{PortableArray, encode_routing_snapshot};

pub mod js;
pub mod js_math;
