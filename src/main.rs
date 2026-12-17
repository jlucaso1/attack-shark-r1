use std::process::ExitCode;
use std::time::Duration;

#[cfg(feature = "config")]
use attack_shark_r1::MouseConfig;
use attack_shark_r1::{
    AttackSharkR1, BatteryStatusFilter, DriverError, UhidBatteryDevice, DEVICE_NAME,
    PRODUCT_ID_WIRED, PRODUCT_ID_WIRELESS, VENDOR_ID,
};

const CLI_FLAG_QUERY_CHARGE: &str = "-query-charge";
const CLI_FLAG_BATTERY: &str = "--battery";
const CLI_FLAG_BATTERY_SHORT: &str = "-b";
const CLI_FLAG_HELP: &str = "--help";
const CLI_FLAG_HELP_SHORT: &str = "-h";
const CLI_FLAG_DAEMON: &str = "--daemon";

const DEFAULT_POLL_INTERVAL_SECS: u64 = 5;
/// One-shot queries retry through several empty interrupt windows
/// because battery packets arrive sporadically.
const QUERY_TIMEOUT_RETRIES: usize = 6;
/// Log once after this many consecutive empty reads (~1 minute) that
/// the mouse is asleep and the last known state is being kept.
const TIMEOUT_LOG_THRESHOLD: u64 = 12;
const STATE_CHARGING: &str = "charging";
const STATE_DISCHARGING: &str = "discharging";

fn is_battery_query_arg(arg: &str) -> bool {
    arg == CLI_FLAG_QUERY_CHARGE || arg == CLI_FLAG_BATTERY || arg == CLI_FLAG_BATTERY_SHORT
}

fn is_help_arg(arg: &str) -> bool {
    arg == CLI_FLAG_HELP || arg == CLI_FLAG_HELP_SHORT
}

fn print_usage() {
    println!("{DEVICE_NAME} daemon");
    println!("Reports battery and charging state to UPower, KDE Plasma, and Waybar.");
    println!();
    println!("Usage:");
    println!("  attack-shark-r1                # Run daemon (default)");
    println!("  attack-shark-r1 {CLI_FLAG_DAEMON}        # Run daemon (same as default)");
    println!("  attack-shark-r1 {CLI_FLAG_QUERY_CHARGE}  # Print battery percentage");
    println!("  attack-shark-r1 {CLI_FLAG_HELP}         # Show this help");
}

/// Reads the virtual power supply the daemon publishes, for use when
/// the USB interface is already claimed by the running daemon.
fn query_percentage_from_sysfs() -> Option<u8> {
    let wireless = format!("{:04X}:{:04X}", VENDOR_ID, PRODUCT_ID_WIRELESS);
    let wired = format!("{:04X}:{:04X}", VENDOR_ID, PRODUCT_ID_WIRED);
    for entry in std::fs::read_dir("/sys/class/power_supply").ok()? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.contains(&wireless) && !name.contains(&wired) {
            continue;
        }
        let Ok(capacity) = std::fs::read_to_string(entry.path().join("capacity")) else {
            continue;
        };
        if let Ok(pct) = capacity.trim().parse::<u8>() {
            return Some(pct);
        }
    }
    None
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();

    let unknown: Vec<&String> = args[1..]
        .iter()
        .filter(|a| {
            !is_battery_query_arg(a) && !is_help_arg(a) && a.as_str() != CLI_FLAG_DAEMON
        })
        .collect();
    if !unknown.is_empty() {
        let names: Vec<&str> = unknown.iter().map(|s| s.as_str()).collect();
        eprintln!("Unknown argument(s): {}", names.join(" "));
        print_usage();
        return ExitCode::from(2);
    }

    if args.iter().any(|a| is_help_arg(a)) {
        print_usage();
        return ExitCode::SUCCESS;
    }

    if args.iter().any(|a| is_battery_query_arg(a)) {
        let usb_result = AttackSharkR1::open().and_then(|mut mouse| {
            mouse
                .get_battery_status_retrying(QUERY_TIMEOUT_RETRIES)
                .map(|s| s.percentage)
        });
        return match usb_result {
            Ok(pct) => {
                println!("{pct}");
                ExitCode::SUCCESS
            }
            Err(e) => match query_percentage_from_sysfs() {
                Some(pct) => {
                    println!("{pct}");
                    ExitCode::SUCCESS
                }
                None => {
                    eprintln!("Error querying battery: {e}");
                    ExitCode::FAILURE
                }
            },
        };
    }

    run_daemon(DEFAULT_POLL_INTERVAL_SECS)
}

#[cfg(feature = "config")]
fn apply_config_if_present(mouse: &mut AttackSharkR1) {
    if let Some(path) = MouseConfig::find_config_file(None) {
        match MouseConfig::load_from_file(&path) {
            Ok(cfg) => {
                if let Err(e) = mouse.apply_config(&cfg) {
                    eprintln!("Warning: failed to apply config from {}: {e}", path.display());
                } else {
                    println!("Applied configuration from {}", path.display());
                }
            }
            Err(e) => {
                eprintln!("Warning: could not parse config {}: {e}", path.display());
            }
        }
    }
}

fn run_daemon(interval_secs: u64) -> ExitCode {
    println!("Starting {DEVICE_NAME} daemon (interval: {interval_secs}s)...");

    let mut virtual_device: Option<UhidBatteryDevice> = None;
    let mut filter = BatteryStatusFilter::new();
    let mut consecutive_timeouts: u64 = 0;
    #[cfg(feature = "config")]
    let mut configured = false;

    loop {
        match AttackSharkR1::open() {
            Ok(mut mouse) => {
                #[cfg(feature = "config")]
                if !configured {
                    apply_config_if_present(&mut mouse);
                    configured = true;
                }

                loop {
                    match mouse.get_battery_status() {
                        Ok(status) => {
                            consecutive_timeouts = 0;
                            if let Some(status) = filter.observe(status) {
                                let state_str = if status.is_charging {
                                    STATE_CHARGING
                                } else {
                                    STATE_DISCHARGING
                                };
                                println!("Battery: {}% [{state_str}]", status.percentage);

                                match virtual_device.as_mut() {
                                    Some(vdev) => {
                                        if let Err(e) =
                                            vdev.update_battery(status.percentage, status.is_charging)
                                        {
                                            eprintln!("Failed to send battery update to kernel: {e}");
                                        }
                                    }
                                    None => {
                                        let pid = if mouse.is_wired() {
                                            PRODUCT_ID_WIRED
                                        } else {
                                            PRODUCT_ID_WIRELESS
                                        };
                                        match UhidBatteryDevice::create(
                                            DEVICE_NAME,
                                            VENDOR_ID as u32,
                                            pid as u32,
                                            status.percentage,
                                            status.is_charging,
                                        ) {
                                            Ok(d) => {
                                                println!("Registered virtual power supply on /dev/uhid.");
                                                virtual_device = Some(d);
                                            }
                                            Err(e) => {
                                                eprintln!("Failed to create UHID virtual device: {e}");
                                                eprintln!("Make sure /dev/uhid is accessible (check udev rules or run as root).");
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Err(DriverError::Usb(rusb::Error::Timeout)) => {
                            // Mouse is asleep or stationary. Keep previous state.
                            consecutive_timeouts += 1;
                            if consecutive_timeouts == TIMEOUT_LOG_THRESHOLD {
                                println!(
                                    "No battery report for a while (mouse asleep); \
                                     keeping last known state in UPower."
                                );
                            }
                        }
                        Err(e) => {
                            println!("Mouse disconnected or USB error: {e}");
                            virtual_device = None;
                            filter.reset();
                            consecutive_timeouts = 0;
                            break;
                        }
                    }

                    std::thread::sleep(Duration::from_secs(interval_secs));
                }
            }
            Err(_) => {
                if virtual_device.is_some() {
                    println!("Mouse disconnected. Removing virtual power supply.");
                    virtual_device = None;
                    filter.reset();
                    consecutive_timeouts = 0;
                }
                #[cfg(feature = "config")]
                {
                    configured = false;
                }
            }
        }

        std::thread::sleep(Duration::from_secs(interval_secs));
    }
}

