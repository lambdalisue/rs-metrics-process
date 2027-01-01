use crate::collector::{self, Metrics};
use opentelemetry::metrics::{AsyncInstrument, Meter};
use std::sync::{Arc, Mutex};

/// Publishes process metrics through an OpenTelemetry [Meter].
///
/// Create one collector per meter and prefix, and keep it alive. Call
/// [collect](Self::collect) periodically or before serving a scrape. Each
/// instrument observes the most recent snapshot without querying the OS again.
#[derive(Clone, Debug)]
pub struct OpenTelemetryCollector {
    snapshot: Arc<Mutex<Metrics>>,
}

impl OpenTelemetryCollector {
    /// Register observable instruments on the supplied meter. Use an empty
    /// prefix for the standard process metric names.
    pub fn new(meter: &Meter, prefix: impl AsRef<str>) -> Self {
        let prefix = prefix.as_ref();
        let snapshot = Arc::new(Mutex::new(Metrics::default()));

        // The Prometheus exporter adds the unit and counter suffixes.
        #[cfg(not(feature = "use-gauge-on-cpu-seconds-total"))]
        let cpu = meter
            .f64_observable_counter(format!("{prefix}process_cpu"))
            .with_unit("s");
        #[cfg(feature = "use-gauge-on-cpu-seconds-total")]
        let cpu = meter.f64_observable_gauge(format!("{prefix}process_cpu_seconds_total"));
        cpu.with_description("Total user and system CPU time spent in seconds.")
            .with_callback(observe(&snapshot, |m| m.cpu_seconds_total))
            .build();

        let gauge = |name: &str,
                     unit: &'static str,
                     description: &'static str,
                     field: fn(&Metrics) -> Option<u64>| {
            meter
                .u64_observable_gauge(format!("{prefix}process_{name}"))
                .with_unit(unit)
                .with_description(description)
                .with_callback(observe(&snapshot, field))
                .build();
        };
        gauge(
            "open_fds",
            "{file_descriptor}",
            "Number of open file descriptors.",
            |m| m.open_fds,
        );
        gauge(
            "max_fds",
            "{file_descriptor}",
            "Maximum number of open file descriptors.",
            |m| m.max_fds,
        );
        gauge(
            "virtual_memory",
            "By",
            "Virtual memory size in bytes.",
            |m| m.virtual_memory_bytes,
        );
        gauge(
            "virtual_memory_max",
            "By",
            "Maximum amount of virtual memory available in bytes.",
            |m| m.virtual_memory_max_bytes,
        );
        gauge(
            "resident_memory",
            "By",
            "Resident memory size in bytes.",
            |m| m.resident_memory_bytes,
        );
        gauge(
            "start_time",
            "s",
            "Start time of the process since unix epoch in seconds.",
            |m| m.start_time_seconds,
        );
        gauge(
            "threads",
            "{thread}",
            "Number of OS threads in the process.",
            |m| m.threads,
        );

        Self { snapshot }
    }

    /// Refresh the process snapshot. Missing measurements are omitted.
    pub fn collect(&self) {
        // Serialize refreshes from clones so an older CPU reading cannot
        // replace a newer one.
        let mut snapshot = self.snapshot.lock().unwrap();
        *snapshot = collector::collect();
    }
}

// The SDK owns callbacks for the lifetime of the meter. A dropped collector
// should not keep reporting its last snapshot.
fn observe<T: 'static>(
    snapshot: &Arc<Mutex<Metrics>>,
    field: fn(&Metrics) -> Option<T>,
) -> impl Fn(&dyn AsyncInstrument<T>) + Send + Sync + 'static {
    let snapshot = Arc::downgrade(snapshot);
    move |observer| {
        let value = snapshot
            .upgrade()
            .and_then(|s| s.lock().ok().and_then(|m| field(&m)));
        if let Some(value) = value {
            observer.observe(value, &[]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::OpenTelemetryCollector;
    use crate::collector::Metrics;
    use opentelemetry::metrics::MeterProvider;
    use opentelemetry_sdk::metrics::SdkMeterProvider;
    use prometheus::{Registry, TextEncoder};

    fn setup() -> (Registry, SdkMeterProvider) {
        let registry = Registry::new();
        let exporter = opentelemetry_prometheus::exporter()
            .with_registry(registry.clone())
            .without_target_info()
            .scope_info_enabled(false)
            .build()
            .unwrap();
        let provider = SdkMeterProvider::builder().with_reader(exporter).build();
        (registry, provider)
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "freebsd",
        target_os = "openbsd"
    ))]
    #[test]
    fn collects_from_a_clone() {
        let (registry, provider) = setup();
        let collector = OpenTelemetryCollector::new(&provider.meter("test"), "");
        collector.clone().collect();
        let output = TextEncoder::new()
            .encode_to_string(&registry.gather())
            .unwrap();
        assert!(output.contains("# TYPE process_cpu_seconds_total "));
        assert!(output.contains("# TYPE process_resident_memory_bytes gauge"));
    }

    #[test]
    fn exports_process_snapshots() {
        let (registry, provider) = setup();
        let meter = provider.meter("test");
        let collector = OpenTelemetryCollector::new(&meter, "app_");
        let render = || {
            TextEncoder::new()
                .encode_to_string(&registry.gather())
                .unwrap()
        };

        assert!(render().is_empty());
        *collector.snapshot.lock().unwrap() = Metrics {
            cpu_seconds_total: Some(1.25),
            open_fds: Some(3),
            max_fds: Some(0),
            virtual_memory_bytes: Some(1024),
            virtual_memory_max_bytes: Some(2048),
            resident_memory_bytes: Some(512),
            start_time_seconds: Some(12345),
            threads: Some(6),
        };
        let first = render();
        for expected in [
            "app_process_cpu_seconds_total 1.25",
            "app_process_open_fds 3",
            "app_process_max_fds 0",
            "app_process_virtual_memory_bytes 1024",
            "app_process_virtual_memory_max_bytes 2048",
            "app_process_resident_memory_bytes 512",
            "app_process_start_time_seconds 12345",
            "app_process_threads 6",
        ] {
            assert!(first.lines().any(|line| line == expected), "{}", first);
        }
        #[cfg(not(feature = "use-gauge-on-cpu-seconds-total"))]
        assert!(first.contains("# TYPE app_process_cpu_seconds_total counter"));
        #[cfg(feature = "use-gauge-on-cpu-seconds-total")]
        assert!(first.contains("# TYPE app_process_cpu_seconds_total gauge"));

        *collector.snapshot.lock().unwrap() = Metrics {
            cpu_seconds_total: Some(2.5),
            ..Metrics::default()
        };
        let second = render();
        assert!(second
            .lines()
            .any(|line| line == "app_process_cpu_seconds_total 2.5"));
        assert!(!second.contains("app_process_open_fds"));

        drop(collector);
        assert!(render().is_empty());
    }
}
