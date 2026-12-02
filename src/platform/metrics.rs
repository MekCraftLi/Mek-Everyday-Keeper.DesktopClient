use crate::core::model::MetricSample;
use crate::core::ports::MetricSampler;
use std::sync::Mutex;
use std::time::Instant;
use sysinfo::{Networks, System};

struct SamplerState {
    sys: System,
    networks: Networks,
    last_sample: Option<Instant>,
}

pub struct SysinfoMetricSampler {
    state: Mutex<SamplerState>,
}

impl Default for SysinfoMetricSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl SysinfoMetricSampler {
    pub fn new() -> Self {
        let mut sys = System::new();
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        let networks = Networks::new_with_refreshed_list();
        Self {
            state: Mutex::new(SamplerState {
                sys,
                networks,
                last_sample: None,
            }),
        }
    }
}

impl MetricSampler for SysinfoMetricSampler {
    fn sample(&self, device_id: &str, ts_ms: i64) -> Result<Vec<MetricSample>, String> {
        let mut st = self.state.lock().map_err(|e| e.to_string())?;
        st.sys.refresh_cpu_usage();
        st.sys.refresh_memory();
        st.networks.refresh();

        let now = Instant::now();
        let elapsed_sec = st
            .last_sample
            .map(|prev| now.duration_since(prev).as_secs_f64().max(0.1))
            .unwrap_or(1.0);
        st.last_sample = Some(now);

        let cpu_pct = st.sys.global_cpu_usage() as f64;
        let used_mem_mb = (st.sys.used_memory() as f64) / (1024.0 * 1024.0);
        let total_mem = st.sys.total_memory().max(1) as f64;
        let mem_pct = (st.sys.used_memory() as f64 / total_mem) * 100.0;

        let mut rx_bytes: u64 = 0;
        let mut tx_bytes: u64 = 0;
        for (_iface, data) in &st.networks {
            rx_bytes = rx_bytes.saturating_add(data.received());
            tx_bytes = tx_bytes.saturating_add(data.transmitted());
        }

        Ok(vec![
            MetricSample {
                device_id: device_id.to_string(),
                metric: "cpu.usage_pct".to_string(),
                ts: ts_ms,
                value: (cpu_pct * 100.0).round() / 100.0,
                labels: None,
            },
            MetricSample {
                device_id: device_id.to_string(),
                metric: "mem.used_mb".to_string(),
                ts: ts_ms,
                value: (used_mem_mb * 10.0).round() / 10.0,
                labels: None,
            },
            MetricSample {
                device_id: device_id.to_string(),
                metric: "mem.usage_pct".to_string(),
                ts: ts_ms,
                value: (mem_pct * 100.0).round() / 100.0,
                labels: None,
            },
            MetricSample {
                device_id: device_id.to_string(),
                metric: "net.rx_bps".to_string(),
                ts: ts_ms,
                value: ((rx_bytes as f64) / elapsed_sec).round(),
                labels: None,
            },
            MetricSample {
                device_id: device_id.to_string(),
                metric: "net.tx_bps".to_string(),
                ts: ts_ms,
                value: ((tx_bytes as f64) / elapsed_sec).round(),
                labels: None,
            },
        ])
    }
}
