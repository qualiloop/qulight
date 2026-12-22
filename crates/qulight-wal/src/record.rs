//! The payload format for OTLP export requests kept in the log.
//!
//! ```text
//! +---------+--------+----------+----------+----------------+---------------------+------+
//! | version | signal | encoding | reserved | project_id i64 | received_unix_nanos | body |
//! |   u8    |   u8   |    u8    |    u8    |      LE        |       u64 LE        |      |
//! +---------+--------+----------+----------+----------------+---------------------+------+
//! ```
//!
//! The body is the OTLP export request exactly as received, after the transport
//! compression (gzip, zstd) is removed: an `Export*ServiceRequest` in protobuf or OTLP JSON.

use std::fmt;

/// Current record format version.
pub const RECORD_VERSION: u8 = 1;
/// Length of the record header before the body.
pub const RECORD_HEADER_LEN: usize = 20;

/// The OTLP signal a request carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Signal {
    /// `ExportTraceServiceRequest`.
    Traces,
    /// `ExportLogsServiceRequest`.
    Logs,
    /// `ExportMetricsServiceRequest`.
    Metrics,
}

impl Signal {
    fn code(self) -> u8 {
        match self {
            Self::Traces => 1,
            Self::Logs => 2,
            Self::Metrics => 3,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Traces),
            2 => Some(Self::Logs),
            3 => Some(Self::Metrics),
            _ => None,
        }
    }

    /// Lowercase name: `traces`, `logs` or `metrics`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Traces => "traces",
            Self::Logs => "logs",
            Self::Metrics => "metrics",
        }
    }
}

/// How the body is encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Encoding {
    /// Binary protobuf.
    Protobuf,
    /// OTLP JSON (the protobuf JSON mapping with OTLP's hex ids).
    Json,
}

impl Encoding {
    fn code(self) -> u8 {
        match self {
            Self::Protobuf => 1,
            Self::Json => 2,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Protobuf),
            2 => Some(Self::Json),
            _ => None,
        }
    }
}

/// Everything about a stored request except its body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordHeader {
    /// Which signal.
    pub signal: Signal,
    /// How the body is encoded.
    pub encoding: Encoding,
    /// Catalog id of the project the request was authenticated for.
    pub project_id: i64,
    /// When the server received the request, nanoseconds since the Unix epoch.
    pub received_unix_nanos: u64,
}

impl RecordHeader {
    /// The header bytes that precede the body in the log.
    #[must_use]
    pub fn encode(&self) -> [u8; RECORD_HEADER_LEN] {
        let mut out = [0u8; RECORD_HEADER_LEN];
        out[0] = RECORD_VERSION;
        out[1] = self.signal.code();
        out[2] = self.encoding.code();
        out[4..12].copy_from_slice(&self.project_id.to_le_bytes());
        out[12..20].copy_from_slice(&self.received_unix_nanos.to_le_bytes());
        out
    }

    /// Splits a log payload into its header and body.
    ///
    /// # Errors
    ///
    /// When the payload is too short or has an unknown version, signal or encoding.
    pub fn decode(payload: &[u8]) -> Result<(Self, &[u8]), RecordError> {
        if payload.len() < RECORD_HEADER_LEN {
            return Err(RecordError(format!(
                "record of {} bytes is shorter than its {RECORD_HEADER_LEN} byte header",
                payload.len()
            )));
        }
        if payload[0] != RECORD_VERSION {
            return Err(RecordError(format!(
                "unknown record version {}",
                payload[0]
            )));
        }
        let signal = Signal::from_code(payload[1])
            .ok_or_else(|| RecordError(format!("unknown signal code {}", payload[1])))?;
        let encoding = Encoding::from_code(payload[2])
            .ok_or_else(|| RecordError(format!("unknown encoding code {}", payload[2])))?;
        let mut id = [0u8; 8];
        id.copy_from_slice(&payload[4..12]);
        let mut nanos = [0u8; 8];
        nanos.copy_from_slice(&payload[12..20]);
        Ok((
            Self {
                signal,
                encoding,
                project_id: i64::from_le_bytes(id),
                received_unix_nanos: u64::from_le_bytes(nanos),
            },
            &payload[RECORD_HEADER_LEN..],
        ))
    }
}

/// A log payload that is not a valid record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordError(String);

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RecordError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trip() {
        let header = RecordHeader {
            signal: Signal::Logs,
            encoding: Encoding::Json,
            project_id: 42,
            received_unix_nanos: 1_733_300_000_123_456_789,
        };
        let mut payload = header.encode().to_vec();
        payload.extend_from_slice(b"{}");
        let (decoded, body) = RecordHeader::decode(&payload).unwrap();
        assert_eq!(decoded, header);
        assert_eq!(body, b"{}");
    }

    #[test]
    fn rejects_short_and_unknown() {
        assert!(RecordHeader::decode(&[1, 2, 3]).is_err());
        let mut bad = RecordHeader {
            signal: Signal::Traces,
            encoding: Encoding::Protobuf,
            project_id: 1,
            received_unix_nanos: 0,
        }
        .encode();
        bad[1] = 9;
        assert!(RecordHeader::decode(&bad).is_err());
        bad[1] = 1;
        bad[0] = 2;
        assert!(RecordHeader::decode(&bad).is_err());
    }
}
