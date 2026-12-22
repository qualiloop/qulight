//! Heap bytes held by a decoded OTLP request, so the in-flight byte budget can count the
//! decoded form as well as the bytes received.
//!
//! The count follows every owned allocation (vector and string capacities, nested values)
//! and adds [`ALLOC_OVERHEAD`] per allocation for allocator bookkeeping and rounding. That
//! overhead is an estimate; the rest is exact for the types below.

use std::mem::size_of;

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{
    AnyValue, EntityRef, InstrumentationScope, KeyValue, any_value,
};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::metrics::v1::{
    Exemplar, ExponentialHistogramDataPoint, HistogramDataPoint, Metric, NumberDataPoint,
    ResourceMetrics, ScopeMetrics, SummaryDataPoint, exponential_histogram_data_point::Buckets,
    metric::Data, summary_data_point::ValueAtQuantile,
};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span, span};

/// Estimated allocator bookkeeping and size-class rounding per allocation.
const ALLOC_OVERHEAD: usize = 16;

/// Heap bytes owned by a value, not counting the value itself.
pub(crate) trait Heap {
    fn heap(&self) -> usize;
}

/// Bytes of one allocation of `bytes`, with overhead; nothing for an empty one.
fn alloc(bytes: usize) -> usize {
    if bytes == 0 {
        0
    } else {
        bytes + ALLOC_OVERHEAD
    }
}

impl Heap for String {
    fn heap(&self) -> usize {
        alloc(self.capacity())
    }
}

impl Heap for u8 {
    fn heap(&self) -> usize {
        0
    }
}

impl Heap for u64 {
    fn heap(&self) -> usize {
        0
    }
}

impl Heap for f64 {
    fn heap(&self) -> usize {
        0
    }
}

impl<T: Heap> Heap for Vec<T> {
    fn heap(&self) -> usize {
        alloc(self.capacity() * size_of::<T>()) + self.iter().map(Heap::heap).sum::<usize>()
    }
}

impl<T: Heap> Heap for Option<T> {
    fn heap(&self) -> usize {
        self.as_ref().map_or(0, Heap::heap)
    }
}

impl Heap for AnyValue {
    fn heap(&self) -> usize {
        match &self.value {
            Some(any_value::Value::StringValue(s)) => s.heap(),
            Some(any_value::Value::BytesValue(b)) => b.heap(),
            Some(any_value::Value::ArrayValue(a)) => a.values.heap(),
            Some(any_value::Value::KvlistValue(kv)) => kv.values.heap(),
            _ => 0,
        }
    }
}

impl Heap for KeyValue {
    fn heap(&self) -> usize {
        self.key.heap() + self.value.heap()
    }
}

impl Heap for EntityRef {
    fn heap(&self) -> usize {
        self.schema_url.heap()
            + self.r#type.heap()
            + self.id_keys.heap()
            + self.description_keys.heap()
    }
}

impl Heap for Resource {
    fn heap(&self) -> usize {
        self.attributes.heap() + self.entity_refs.heap()
    }
}

impl Heap for InstrumentationScope {
    fn heap(&self) -> usize {
        self.name.heap() + self.version.heap() + self.attributes.heap()
    }
}

// ---- Traces ----

impl Heap for ExportTraceServiceRequest {
    fn heap(&self) -> usize {
        self.resource_spans.heap()
    }
}

impl Heap for ResourceSpans {
    fn heap(&self) -> usize {
        self.resource.heap() + self.scope_spans.heap() + self.schema_url.heap()
    }
}

impl Heap for ScopeSpans {
    fn heap(&self) -> usize {
        self.scope.heap() + self.spans.heap() + self.schema_url.heap()
    }
}

impl Heap for Span {
    fn heap(&self) -> usize {
        self.trace_id.heap()
            + self.span_id.heap()
            + self.trace_state.heap()
            + self.parent_span_id.heap()
            + self.name.heap()
            + self.attributes.heap()
            + self.events.heap()
            + self.links.heap()
            + self.status.as_ref().map_or(0, |s| s.message.heap())
    }
}

impl Heap for span::Event {
    fn heap(&self) -> usize {
        self.name.heap() + self.attributes.heap()
    }
}

impl Heap for span::Link {
    fn heap(&self) -> usize {
        self.trace_id.heap()
            + self.span_id.heap()
            + self.trace_state.heap()
            + self.attributes.heap()
    }
}

// ---- Logs ----

impl Heap for ExportLogsServiceRequest {
    fn heap(&self) -> usize {
        self.resource_logs.heap()
    }
}

impl Heap for ResourceLogs {
    fn heap(&self) -> usize {
        self.resource.heap() + self.scope_logs.heap() + self.schema_url.heap()
    }
}

impl Heap for ScopeLogs {
    fn heap(&self) -> usize {
        self.scope.heap() + self.log_records.heap() + self.schema_url.heap()
    }
}

impl Heap for LogRecord {
    fn heap(&self) -> usize {
        self.severity_text.heap()
            + self.body.heap()
            + self.attributes.heap()
            + self.trace_id.heap()
            + self.span_id.heap()
            + self.event_name.heap()
    }
}

// ---- Metrics ----

impl Heap for ExportMetricsServiceRequest {
    fn heap(&self) -> usize {
        self.resource_metrics.heap()
    }
}

impl Heap for ResourceMetrics {
    fn heap(&self) -> usize {
        self.resource.heap() + self.scope_metrics.heap() + self.schema_url.heap()
    }
}

impl Heap for ScopeMetrics {
    fn heap(&self) -> usize {
        self.scope.heap() + self.metrics.heap() + self.schema_url.heap()
    }
}

impl Heap for Metric {
    fn heap(&self) -> usize {
        let data = match &self.data {
            Some(Data::Gauge(g)) => g.data_points.heap(),
            Some(Data::Sum(s)) => s.data_points.heap(),
            Some(Data::Histogram(h)) => h.data_points.heap(),
            Some(Data::ExponentialHistogram(h)) => h.data_points.heap(),
            Some(Data::Summary(s)) => s.data_points.heap(),
            None => 0,
        };
        self.name.heap() + self.description.heap() + self.unit.heap() + self.metadata.heap() + data
    }
}

impl Heap for Exemplar {
    fn heap(&self) -> usize {
        self.filtered_attributes.heap() + self.span_id.heap() + self.trace_id.heap()
    }
}

impl Heap for NumberDataPoint {
    fn heap(&self) -> usize {
        self.attributes.heap() + self.exemplars.heap()
    }
}

impl Heap for HistogramDataPoint {
    fn heap(&self) -> usize {
        self.attributes.heap()
            + self.bucket_counts.heap()
            + self.explicit_bounds.heap()
            + self.exemplars.heap()
    }
}

impl Heap for Buckets {
    fn heap(&self) -> usize {
        self.bucket_counts.heap()
    }
}

impl Heap for ExponentialHistogramDataPoint {
    fn heap(&self) -> usize {
        self.attributes.heap() + self.positive.heap() + self.negative.heap() + self.exemplars.heap()
    }
}

impl Heap for SummaryDataPoint {
    fn heap(&self) -> usize {
        // Quantile values hold no heap data of their own.
        self.attributes.heap()
            + alloc(self.quantile_values.capacity() * size_of::<ValueAtQuantile>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans};

    #[test]
    fn counts_capacities_and_nested_values() {
        let attr = KeyValue {
            key: "k".repeat(10),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue("v".repeat(1000))),
            }),
            ..KeyValue::default()
        };
        let span = Span {
            trace_id: vec![1; 16],
            span_id: vec![2; 8],
            attributes: vec![attr],
            ..Span::default()
        };
        let req = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![span],
                    ..ScopeSpans::default()
                }],
                ..ResourceSpans::default()
            }],
        };
        let n = req.heap();
        let at_least = 1000 + 10 + 16 + 8 + size_of::<Span>() + size_of::<KeyValue>();
        assert!(n >= at_least, "{n} < {at_least}");
        assert!(n < at_least + 1024, "{n} counts far too much");
        assert_eq!(ExportTraceServiceRequest::default().heap(), 0);
    }
}
