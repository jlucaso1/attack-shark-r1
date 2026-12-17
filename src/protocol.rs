#[cfg(feature = "polling-rate")]
use std::fmt;
use std::time::{Duration, Instant};

use device_driver::{FieldsetMetadata, RegisterInterface, RegisterInterfaceBase};
use rusb::{DeviceHandle, GlobalContext};

use crate::error::DriverError;

pub const VENDOR_ID: u16 = 0x1d57;
pub const PRODUCT_ID_WIRELESS: u16 = 0xfa60;
pub const PRODUCT_ID_WIRED: u16 = 0xfa61;
pub const INTERFACE_NUMBER: u8 = 2;
pub const ENDPOINT_INTERRUPT_IN: u8 = 0x83;

pub const REGISTER_BATTERY: u8 = 0x03;
pub const REGISTER_DPI: u8 = 0x04;
pub const REGISTER_SLEEP_TIMES: u8 = 0x05;
pub const REGISTER_POLLING_RATE: u8 = 0x06;

pub const DEVICE_ID_ATTACK_SHARK_R1: u8 = 0x10;
/// Vendor input reports share EP 0x83. Byte 0 is the report ID, byte 1 the
/// device ID and byte 2 the event code; only event 0x40 (and the 0x41
/// variant seen on sibling models) carries battery state:
/// `[0x03, 0x10, 0x40, state, level]` with level in 1..=10 (tenths).
/// Event 0x10 is a DPI stage change and 0x50 a command ACK; both must not
/// be interpreted as battery readings.
pub const VENDOR_REPORT_ID: u8 = 0x03;
pub const EVENT_BATTERY: u8 = 0x40;
pub const EVENT_BATTERY_ALT: u8 = 0x41;
pub const EVENT_DPI_STAGE: u8 = 0x10;
pub const EVENT_COMMAND_ACK: u8 = 0x50;
/// Battery state byte (packet byte 3, verified against official software
/// handling and multiple independent drivers for this receiver family).
pub const BATTERY_STATE_DISCHARGING: u8 = 0x01;
pub const BATTERY_STATE_FULLY_CHARGED: u8 = 0x02;
pub const BATTERY_STATE_CHARGING: u8 = 0x03;
pub const BATTERY_STATE_CHARGING_DOCK: u8 = 0x80;
pub const BATTERY_STATUS_READY: u8 = EVENT_BATTERY;
pub const BATTERY_MAX_TENTHS: u8 = 10;
pub const MIN_BATTERY_REPORT_LEN: usize = 5;
pub const INTERRUPT_BUFFER_LEN: usize = 64;

pub const USB_REQ_TYPE_IN_DEVICE: u8 = 0x80;
pub const USB_REQ_GET_DESCRIPTOR: u8 = 0x06;
pub const USB_DESC_TYPE_DEVICE: u16 = 0x0100;
pub const USB_DEVICE_DESC_LEN: usize = 18;

pub const USB_REQ_TYPE_CLASS_INTERFACE_OUT: u8 = 0x21;
pub const USB_HID_REQ_SET_REPORT: u8 = 0x09;
pub const USB_HID_REPORT_TYPE_FEATURE: u16 = 0x0300;

pub const TIMEOUT_INTERRUPT: Duration = Duration::from_millis(1500);
pub const TIMEOUT_CONTROL: Duration = Duration::from_millis(1500);
pub const TIMEOUT_LIVENESS: Duration = Duration::from_millis(200);
pub const TIMEOUT_WIRED_LIVENESS: Duration = Duration::from_millis(500);
pub const TIMEOUT_ACK: Duration = Duration::from_millis(800);

#[cfg(feature = "polling-rate")]
pub const POLLING_RATE_125_HZ: u32 = 125;
#[cfg(feature = "polling-rate")]
pub const POLLING_RATE_250_HZ: u32 = 250;
#[cfg(feature = "polling-rate")]
pub const POLLING_RATE_500_HZ: u32 = 500;
#[cfg(feature = "polling-rate")]
pub const POLLING_RATE_1000_HZ: u32 = 1000;

// Compile DDSL hardware register specification.
device_driver::compile!(
    manifest: "attack_shark_r1.ddsl"
);

/// Polling rate options.
#[cfg(feature = "polling-rate")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum PollingRate {
    Hz125 = 0xf708,
    Hz250 = 0xfb04,
    Hz500 = 0xfd02,
    Hz1000 = 0xfe01,
}

#[cfg(feature = "polling-rate")]
impl PollingRate {
    pub fn as_hz(&self) -> u32 {
        match self {
            PollingRate::Hz125 => POLLING_RATE_125_HZ,
            PollingRate::Hz250 => POLLING_RATE_250_HZ,
            PollingRate::Hz500 => POLLING_RATE_500_HZ,
            PollingRate::Hz1000 => POLLING_RATE_1000_HZ,
        }
    }
}

#[cfg(feature = "polling-rate")]
impl TryFrom<u32> for PollingRate {
    type Error = DriverError;

    fn try_from(val: u32) -> Result<Self, Self::Error> {
        match val {
            POLLING_RATE_125_HZ => Ok(PollingRate::Hz125),
            POLLING_RATE_250_HZ => Ok(PollingRate::Hz250),
            POLLING_RATE_500_HZ => Ok(PollingRate::Hz500),
            POLLING_RATE_1000_HZ => Ok(PollingRate::Hz1000),
            other => Err(DriverError::InvalidPollingRate(other)),
        }
    }
}

#[cfg(feature = "polling-rate")]
impl fmt::Display for PollingRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}Hz", self.as_hz())
    }
}

/// Parsed battery fields from a validated vendor battery packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatteryPacket {
    pub state: u8,
    /// Raw level in tenths (0..=10) for the R1.
    pub level_raw: u8,
    /// Trailing bytes present in extended 8-byte variants. Not interpreted.
    pub extra: [u8; 3],
}

fn debug_log_raw_packet(packet: &[u8]) {
    if std::env::var_os("ATTACK_SHARK_R1_DEBUG_RAW").is_some() {
        let hex: Vec<String> = packet.iter().map(|b| format!("{b:02x}")).collect();
        eprintln!("EP 0x{ENDPOINT_INTERRUPT_IN:02x} len={} {}", packet.len(), hex.join(" "));
    }
}

/// Classifies one packet received on the vendor interrupt endpoint.
///
/// Returns `Ok(Some(..))` only for a genuine battery packet
/// `[0x03, 0x10, 0x40, state, level]` with level in tenths. DPI stage
/// notifications, command ACKs, truncated packets and any other packet
/// are `Ok(None)` and must be ignored by the caller, never read as a
/// battery level.
pub fn parse_vendor_packet(packet: &[u8]) -> Result<Option<BatteryPacket>, DriverError> {
    debug_log_raw_packet(packet);
    if packet.len() < MIN_BATTERY_REPORT_LEN {
        return Ok(None);
    }
    let is_battery = packet[0] == VENDOR_REPORT_ID
        && packet[1] == DEVICE_ID_ATTACK_SHARK_R1
        && (packet[2] == EVENT_BATTERY || packet[2] == EVENT_BATTERY_ALT);
    if !is_battery {
        return Ok(None);
    }
    let level_raw = packet[4];
    if level_raw > BATTERY_MAX_TENTHS {
        return Ok(None);
    }
    let mut extra = [0u8; 3];
    for (i, slot) in extra.iter_mut().enumerate() {
        if let Some(byte) = packet.get(5 + i) {
            *slot = *byte;
        }
    }
    Ok(Some(BatteryPacket {
        state: packet[3],
        level_raw,
        extra,
    }))
}

/// Computes the timeout for the next interrupt read before `deadline`.
///
/// Returns `None` once the deadline has passed. Positive remainders are
/// rounded up to at least 1 ms: rusb converts durations with
/// `as_millis()`, so a sub-millisecond remainder would become a zero
/// timeout, which libusb treats as "block indefinitely".
fn remaining_read_timeout(deadline: Instant, now: Instant) -> Option<Duration> {
    let remaining = deadline.checked_duration_since(now)?;
    if remaining.is_zero() {
        return None;
    }
    Some(remaining.max(Duration::from_millis(1)))
}

/// USB HID transport for device-driver.
pub struct UsbTransport {
    pub(crate) handle: DeviceHandle<GlobalContext>,
    pub(crate) is_wired: bool,
    kernel_driver_was_active: bool,
}

impl UsbTransport {
    pub fn new(handle: DeviceHandle<GlobalContext>, is_wired: bool) -> Result<Self, DriverError> {
        let kernel_driver_was_active = handle.kernel_driver_active(INTERFACE_NUMBER).unwrap_or(false);
        if kernel_driver_was_active {
            let _ = handle.detach_kernel_driver(INTERFACE_NUMBER);
        }

        handle
            .claim_interface(INTERFACE_NUMBER)
            .map_err(DriverError::ClaimInterface)?;

        Ok(Self {
            handle,
            is_wired,
            kernel_driver_was_active,
        })
    }

    pub fn is_wired(&self) -> bool {
        self.is_wired
    }

    /// Probes the USB connection to verify the device is still physically connected.
    pub fn check_liveness(&mut self, timeout: Duration) -> Result<(), DriverError> {
        let mut desc_buf = [0u8; USB_DEVICE_DESC_LEN];
        self.handle.read_control(
            USB_REQ_TYPE_IN_DEVICE,
            USB_REQ_GET_DESCRIPTOR,
            USB_DESC_TYPE_DEVICE,
            0,
            &mut desc_buf,
            timeout,
        )?;
        Ok(())
    }
}

impl Drop for UsbTransport {
    fn drop(&mut self) {
        let _ = self.handle.release_interface(INTERFACE_NUMBER);
        if self.kernel_driver_was_active {
            let _ = self.handle.attach_kernel_driver(INTERFACE_NUMBER);
        }
    }
}

impl RegisterInterfaceBase for UsbTransport {
    type Error = DriverError;
    type AddressType = u8;
}

impl RegisterInterface for UsbTransport {
    fn read_register(
        &mut self,
        address: Self::AddressType,
        data: &mut [u8],
        _metadata: &FieldsetMetadata,
    ) -> Result<(), Self::Error> {
        match address {
            REGISTER_BATTERY => {
                if !self.is_wired {
                    // The endpoint also carries DPI stage notifications and
                    // command ACKs. Keep reading until a genuine battery
                    // packet arrives or the overall deadline expires.
                    let deadline = Instant::now() + TIMEOUT_INTERRUPT;
                    let mut buf = [0u8; INTERRUPT_BUFFER_LEN];
                    loop {
                        let Some(remaining) =
                            remaining_read_timeout(deadline, Instant::now())
                        else {
                            // Dongle received no battery packet (mouse is asleep).
                            // Verify that the dongle itself is still connected to USB.
                            self.check_liveness(TIMEOUT_LIVENESS)?;
                            return Err(DriverError::Usb(rusb::Error::Timeout));
                        };
                        let read_len = match self.handle.read_interrupt(
                            ENDPOINT_INTERRUPT_IN,
                            &mut buf,
                            remaining,
                        ) {
                            Ok(n) => n,
                            Err(rusb::Error::Timeout) => continue,
                            Err(e) => return Err(DriverError::Usb(e)),
                        };
                        match parse_vendor_packet(&buf[..read_len])? {
                            Some(_) => {
                                data.fill(0);
                                let copy_len = read_len.min(data.len());
                                data[..copy_len].copy_from_slice(&buf[..copy_len]);
                                break;
                            }
                            None => continue,
                        }
                    }
                } else {
                    // Verify that the wired USB mouse is still physically connected.
                    self.check_liveness(TIMEOUT_WIRED_LIVENESS)?;

                    data.fill(0);
                    if data.len() >= MIN_BATTERY_REPORT_LEN {
                        // Wired mode exposes no battery telemetry on this
                        // endpoint, so report the known charging state at
                        // full level instead of inventing a reading.
                        data[0] = REGISTER_BATTERY;
                        data[1] = DEVICE_ID_ATTACK_SHARK_R1;
                        data[2] = BATTERY_STATUS_READY;
                        data[3] = BATTERY_STATE_CHARGING;
                        data[4] = BATTERY_MAX_TENTHS;
                    }
                }
                Ok(())
            }
            other => Err(DriverError::Protocol(format!(
                "Read not supported for register 0x{other:02x}"
            ))),
        }
    }

    fn write_register(
        &mut self,
        address: Self::AddressType,
        data: &mut [u8],
        _metadata: &FieldsetMetadata,
    ) -> Result<(), Self::Error> {
        let w_value = USB_HID_REPORT_TYPE_FEATURE | (address as u16);
        self.handle.write_control(
            USB_REQ_TYPE_CLASS_INTERFACE_OUT,
            USB_HID_REQ_SET_REPORT,
            w_value,
            INTERFACE_NUMBER as u16,
            data,
            TIMEOUT_CONTROL,
        )?;

        // Wireless mouse confirms writes on interrupt endpoint
        if !self.is_wired {
            let mut ack_buf = [0u8; MIN_BATTERY_REPORT_LEN];
            let _ = self.handle.read_interrupt(
                ENDPOINT_INTERRUPT_IN,
                &mut ack_buf,
                TIMEOUT_ACK,
            );
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_genuine_battery_packet() {
        let pkt = [0x03, 0x10, 0x40, BATTERY_STATE_FULLY_CHARGED, 10];
        let parsed = parse_vendor_packet(&pkt).unwrap().unwrap();
        assert_eq!(parsed.state, BATTERY_STATE_FULLY_CHARGED);
        assert_eq!(parsed.level_raw, 10);
    }

    #[test]
    fn parses_extended_battery_packet() {
        let pkt = [0x03, 0x10, 0x40, BATTERY_STATE_DISCHARGING, 3, 0, 0, 0];
        let parsed = parse_vendor_packet(&pkt).unwrap().unwrap();
        assert_eq!(parsed.level_raw, 3);
        assert_eq!(parsed.extra, [0, 0, 0]);
    }

    #[test]
    fn dpi_stage_packet_is_not_battery() {
        // [report, device, event DPI, stage, 0x00]: byte 4 was previously
        // misread as a battery level.
        let pkt = [0x03, 0x10, EVENT_DPI_STAGE, 3, 0x00];
        assert_eq!(parse_vendor_packet(&pkt).unwrap(), None);
    }

    #[test]
    fn command_ack_packet_is_not_battery() {
        // ACK byte 4 is the acknowledged report ID, not a level.
        let pkt = [0x03, 0x10, EVENT_COMMAND_ACK, 0x00, 0x06];
        assert_eq!(parse_vendor_packet(&pkt).unwrap(), None);
    }

    #[test]
    fn wrong_device_or_level_is_not_battery() {
        let wrong_device = [0x03, 0x55, 0x40, 0x01, 55];
        assert_eq!(parse_vendor_packet(&wrong_device).unwrap(), None);
        let impossible_level = [0x03, 0x10, 0x40, 0x01, 42];
        assert_eq!(parse_vendor_packet(&impossible_level).unwrap(), None);
    }

    #[test]
    fn sub_millisecond_remainder_rounds_up_to_1ms() {
        let now = Instant::now();
        let deadline = now + Duration::from_micros(500);
        assert_eq!(
            remaining_read_timeout(deadline, now),
            Some(Duration::from_millis(1))
        );
    }

    #[test]
    fn past_deadline_has_no_read_timeout() {
        let now = Instant::now();
        assert_eq!(remaining_read_timeout(now, now), None);
        let later = now + Duration::from_millis(10);
        assert_eq!(
            remaining_read_timeout(now + Duration::from_millis(5), later),
            None
        );
        assert_eq!(
            remaining_read_timeout(now + Duration::from_millis(5), now),
            Some(Duration::from_millis(5))
        );
    }

    #[test]
    fn short_packet_is_ignored_not_battery() {
        assert_eq!(parse_vendor_packet(&[0x03, 0x10, 0x40]).unwrap(), None);
        assert_eq!(parse_vendor_packet(&[]).unwrap(), None);
    }
}
