use std::sync::LazyLock;
use std::time::Duration;

use clap::Parser as _;
use rumqttc::{AsyncClient, QoS};
use sysinfo::{
    Components, CpuRefreshKind, MemoryRefreshKind, Motherboard, Product, RefreshKind, System,
};
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};

mod cli;
mod mqtt;

const RETAIN: bool = cfg!(not(debug_assertions));
const QOS: QoS = QoS::AtLeastOnce;
const INTERVAL: Duration = Duration::from_mins(1);

static HOSTNAME: LazyLock<String> =
    LazyLock::new(|| System::host_name().expect("Hostname should be acquirable"));

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let matches = cli::Cli::parse();

    eprintln!("Hostname: {}", HOSTNAME.as_str());
    eprintln!("MQTT Broker: {}:{}", matches.broker, matches.port);

    let client = mqtt::connect(
        &matches.broker,
        matches.port,
        matches.username.as_deref(),
        matches.password.as_deref(),
        HOSTNAME.as_str(),
    )
    .await;

    on_start(&client).await.expect("Initial publish");

    eprintln!("Initial MQTT publish done. Starting to publish live data now...");

    let mut interval = tokio::time::interval(INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        on_loop(&client).await.expect("Regular update");
    }
}

async fn on_start(client: &AsyncClient) -> Result<(), rumqttc::ClientError> {
    #[expect(clippy::min_ident_chars)]
    async fn p<P: ToString + Send>(
        client: &AsyncClient,
        topic_part: &str,
        payload: P,
    ) -> Result<(), rumqttc::ClientError> {
        let topic = format!("{}/{topic_part}", HOSTNAME.as_str());
        let payload = payload.to_string();
        client.publish(topic, QOS, RETAIN, payload.trim()).await
    }

    /// publish optional
    async fn po<P: ToString + Send>(
        client: &AsyncClient,
        topic_part: &str,
        payload: Option<P>,
    ) -> Result<(), rumqttc::ClientError> {
        if let Some(payload) = payload {
            p(client, topic_part, payload).await?;
        }
        Ok(())
    }

    /// publish result
    async fn pr<P: ToString + Send, E>(
        client: &AsyncClient,
        topic_part: &str,
        payload: Result<P, E>,
    ) -> Result<(), rumqttc::ClientError> {
        if let Ok(payload) = payload {
            p(client, topic_part, payload).await?;
        }
        Ok(())
    }

    {
        let topic_part = concat!(env!("CARGO_PKG_NAME"), "/repository");
        p(client, topic_part, env!("CARGO_PKG_REPOSITORY")).await?;

        let topic_part = concat!(env!("CARGO_PKG_NAME"), "/version");
        p(client, topic_part, env!("CARGO_PKG_VERSION")).await?;
    }

    let boot_time = System::boot_time()
        .ok()
        .and_then(|boot_time| boot_time.try_into().ok())
        .and_then(|secs| OffsetDateTime::from_unix_timestamp(secs).ok())
        .and_then(|dt| Some(dt.to_offset(UtcOffset::local_offset_at(dt).ok()?)))
        .and_then(|dt| dt.format(&Rfc3339).ok());
    if let Some(boot_time) = boot_time {
        p(client, "boot-time", boot_time).await?;
    }

    p(client, "os/distribution", System::distribution_id()).await?;
    pr(client, "os/name", System::name()).await?;
    pr(client, "os/version", System::long_os_version()).await?;
    pr(client, "os/kernel", System::kernel_version()).await?;

    p(client, "cpu/arch", System::cpu_arch()).await?;
    pr(client, "cpu/cores", System::physical_core_count()).await?;

    if let Ok(sys) =
        System::new_with_specifics(RefreshKind::nothing().with_cpu(CpuRefreshKind::nothing()))
    {
        let cpus = sys.cpus();

        p(client, "cpu/threads", cpus.len()).await?;

        let mut brands = cpus
            .iter()
            .map(sysinfo::Cpu::brand)
            .map(str::trim)
            .filter(|brand| !brand.is_empty())
            .collect::<Vec<_>>();
        brands.sort_unstable();
        brands.dedup();
        p(client, "cpu/brand", brands.join("; ")).await?;

        let mut vendors = cpus
            .iter()
            .map(sysinfo::Cpu::vendor_id)
            .map(str::trim)
            .filter(|vendor| !vendor.is_empty())
            .collect::<Vec<_>>();
        vendors.sort_unstable();
        vendors.dedup();
        p(client, "cpu/vendor", vendors.join("; ")).await?;
    }

    if let Ok(motherboard) = Motherboard::new() {
        po(client, "motherboard/name", motherboard.name()).await?;
        po(client, "motherboard/vendor", motherboard.vendor_name()).await?;
        po(client, "motherboard/version", motherboard.version()).await?;
    }

    pr(client, "product/name", Product::name()).await?;
    pr(client, "product/family", Product::family()).await?;
    pr(
        client,
        "product/stock_keeping_unit",
        Product::stock_keeping_unit(),
    )
    .await?;
    pr(client, "product/vendor", Product::vendor_name()).await?;
    pr(client, "product/version", Product::version()).await?;

    Ok(())
}

macro_rules! topic {
    ($first:literal $(, $rest:literal)*) => {{
        const SUFFIX: &str = concat!("/", $first $(, "/", $rest)*);
        let mut topic = String::with_capacity(HOSTNAME.len() + SUFFIX.len());
        topic.push_str(&HOSTNAME);
        topic.push_str(SUFFIX);
        topic
    }};
}

async fn on_loop(client: &AsyncClient) -> Result<(), rumqttc::ClientError> {
    #[expect(clippy::min_ident_chars)]
    async fn p<P: ToString + Send>(
        client: &AsyncClient,
        topic: String,
        payload: P,
    ) -> Result<(), rumqttc::ClientError> {
        let payload = payload.to_string();
        client.publish(topic, QOS, false, payload).await
    }

    if let Ok(uptime) = System::uptime() {
        p(client, topic!("uptime"), format_uptime(uptime)).await?;
    }

    if let Ok(load) = System::load_average() {
        p(client, topic!("load/one"), load.one).await?;
        p(client, topic!("load/five"), load.five).await?;
        p(client, topic!("load/fifteen"), load.fifteen).await?;
    }

    // RAM & SWAP
    #[expect(clippy::cast_precision_loss)]
    if let Ok(sys) = System::new_with_specifics(
        RefreshKind::nothing().with_memory(MemoryRefreshKind::everything()),
    ) {
        const MB: f64 = (1_u32 << 20) as f64;

        /// publish bytes
        macro_rules! pb {
            ($kind:literal, $name:literal, $value:expr) => {
                p(client, topic!($kind, "bytes", $name), $value).await?;
                p(client, topic!($kind, "mb", $name), $value as f64 / MB).await?;
            };
        }

        pb!("memory", "total", sys.total_memory());
        pb!("memory", "free", sys.free_memory());
        pb!("memory", "available", sys.available_memory());
        pb!("memory", "used", sys.used_memory());

        pb!("swap", "total", sys.total_swap());
        pb!("swap", "free", sys.free_swap());
        pb!("swap", "used", sys.used_swap());

        /// publish percentages
        macro_rules! pp {
            ($kind:literal, $name:literal, $value:expr, $total:expr) => {{
                let value = $value as f64 / $total;
                p(client, topic!($kind, "percentage", $name), value).await?;
            }};
        }

        let total = sys.total_memory() as f64 / 100.0;
        pp!("memory", "free", sys.free_memory(), total);
        pp!("memory", "available", sys.available_memory(), total);
        pp!("memory", "used", sys.used_memory(), total);

        let total = sys.total_swap() as f64 / 100.0;
        pp!("swap", "free", sys.free_swap(), total);
        pp!("swap", "used", sys.used_swap(), total);
    }

    if let Ok(components) = Components::new_with_refreshed_list() {
        for comp in &components {
            const TOPIC_PART: &str = "/component-temperature/";

            let Some(temp) = comp.temperature().filter(|temp| temp.is_finite()) else {
                continue;
            };
            let label = comp
                .label()
                .trim()
                .replace(|char: char| !char.is_ascii_alphanumeric(), "-");
            let mut topic = String::with_capacity(HOSTNAME.len() + TOPIC_PART.len() + label.len());
            topic.push_str(&HOSTNAME);
            topic.push_str(TOPIC_PART);
            topic.push_str(&label);
            p(client, topic, temp).await?;
        }
    }

    // Ignore errors and override multiple batteries over the same topics
    // Not sure how to handle multiple batteries better and simply using the first wont solve it as the order might be mixed up.
    // Most devices have no or a single battery so thats fine with them?
    if let Ok(batteries) = starship_battery::Manager::new().and_then(|manager| manager.batteries())
    {
        for battery in batteries.flatten() {
            p(client, topic!("battery/state"), battery.state()).await?;
            let charge = battery.state_of_charge().value;
            p(client, topic!("battery/charge"), charge).await?;
            let health = battery.state_of_health().value;
            p(client, topic!("battery/health"), health).await?;
            if let Some(cycle_count) = battery.cycle_count() {
                let topic = topic!("battery/cycle_count");
                p(client, topic, cycle_count).await?;
            }
        }
    }

    Ok(())
}

fn format_uptime(uptime: u64) -> String {
    #[expect(clippy::cast_precision_loss)]
    let seconds = uptime as f64;
    let minutes = seconds / 60.0;
    if minutes < 100.0 {
        return format!("{minutes:.1} minutes");
    }
    let hours = minutes / 60.0;
    if hours < 24.0 {
        return format!("{hours:.1} hours");
    }
    let days = hours / 24.0;
    format!("{days:.1} days")
}

#[test]
fn format_days_examples() {
    assert_eq!(format_uptime(30), "0.5 minutes");
    assert_eq!(format_uptime(60 * 5), "5.0 minutes");
    assert_eq!(format_uptime(60 * 90), "90.0 minutes");
    assert_eq!(format_uptime(60 * 60 * 5), "5.0 hours");
    assert_eq!(format_uptime(60 * 60 * 20), "20.0 hours");
    assert_eq!(format_uptime(60 * 60 * 24 * 5), "5.0 days");
}
