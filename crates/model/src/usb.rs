//! Saved host USB passthrough device definitions for QEMU disk guests.
use super::Invalid;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fmt, str::FromStr};

/// A saved USB host device rule on a machine definition.
/// Matches by USB vendor/product IDs, and optionally pins to a specific host bus and port path.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsbDevice {
    /// Four-digit hex USB vendor ID (for example `046d`).
    pub vendor: String,
    /// Four-digit hex USB product ID (for example `c52b`).
    pub product: String,
    /// Optional host USB bus number when pinned to a physical port (requires `port`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bus: Option<u16>,
    /// Optional host USB port path such as `1.2` when pinned to a physical port (requires `bus`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    /// Optional human-readable product description saved for display.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
}

impl UsbDevice {
    pub const MAX_PER_MACHINE: usize = 8;
    pub const MAX_PORT_CHARS: usize = 32;
    pub const MAX_LABEL_CHARS: usize = 120;

    fn valid_hex4(value: &str) -> bool {
        value.len() == 4 && value.bytes().all(|b| b.is_ascii_hexdigit())
    }

    fn valid_port(port: &str) -> bool {
        !port.is_empty()
            && port.len() <= Self::MAX_PORT_CHARS
            && port.split('.').all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
    }

    pub fn normalized(&self) -> Self {
        Self {
            vendor: self.vendor.trim().to_ascii_lowercase(),
            product: self.product.trim().to_ascii_lowercase(),
            bus: self.bus,
            port: self.port.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
            label: self.label.trim().to_owned(),
        }
    }

    pub fn validate(&self) -> Result<(), Invalid> {
        if !Self::valid_hex4(&self.vendor) || !Self::valid_hex4(&self.product) {
            return Err(Invalid::UsbDevice("Use 4-digit hex USB vendor and product IDs such as 046d:c52b.".into()));
        }
        match (self.bus, &self.port) {
            (None, None) => {}
            (Some(bus), Some(port)) if bus > 0 && Self::valid_port(port) => {}
            (Some(_), None) | (None, Some(_)) => {
                return Err(Invalid::UsbDevice(
                    "Pinning a USB device to a physical port requires both bus and port (for example 046d:c52b@1-2.1)."
                        .into(),
                ));
            }
            _ => {
                return Err(Invalid::UsbDevice(
                    "Use a USB bus number of at least 1 and a numeric port path such as 1 or 2.1.".into(),
                ));
            }
        }
        if self.label.chars().count() > Self::MAX_LABEL_CHARS || self.label.chars().any(char::is_control) {
            return Err(Invalid::UsbDevice(
                "USB device labels hold at most 120 plain characters without control characters.".into(),
            ));
        }
        Ok(())
    }

    pub fn validate_all(devices: &[Self]) -> Result<(), Invalid> {
        if devices.len() > Self::MAX_PER_MACHINE {
            return Err(Invalid::UsbDevice(format!("Save at most {} USB devices per machine.", Self::MAX_PER_MACHINE)));
        }
        let mut seen = HashSet::new();
        for device in devices {
            device.validate()?;
            let key = (
                device.vendor.to_ascii_lowercase(),
                device.product.to_ascii_lowercase(),
                device.bus,
                device.port.clone(),
            );
            if !seen.insert(key) {
                return Err(Invalid::UsbDevice(format!("Duplicate saved USB device {}.", device.spec())));
            }
        }
        Ok(())
    }

    pub fn vendor_id(&self) -> Option<u16> {
        u16::from_str_radix(self.vendor.trim(), 16).ok()
    }

    pub fn product_id(&self) -> Option<u16> {
        u16::from_str_radix(self.product.trim(), 16).ok()
    }

    pub fn spec(&self) -> String {
        let vendor = self.vendor.to_ascii_lowercase();
        let product = self.product.to_ascii_lowercase();
        match (self.bus, &self.port) {
            (Some(bus), Some(port)) => format!("{vendor}:{product}@{bus}-{port}"),
            _ => format!("{vendor}:{product}"),
        }
    }

    pub fn display_name(&self) -> String {
        let label = self.label.trim();
        if label.is_empty() { self.spec() } else { format!("{label} ({})", self.spec()) }
    }

    /// Deterministic QEMU `usb-host` device ID (`qdev` ID) unique per machine rule.
    pub fn qdev_id(&self) -> String {
        let vendor = self.vendor.to_ascii_lowercase();
        let product = self.product.to_ascii_lowercase();
        match (self.bus, &self.port) {
            (Some(bus), Some(port)) => format!("usb-{vendor}-{product}-b{bus}-{}", port.replace('.', "_")),
            _ => format!("usb-{vendor}-{product}"),
        }
    }
}

impl fmt::Display for UsbDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.spec())
    }
}

impl FromStr for UsbDevice {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        let (ids, location) = match trimmed.split_once('@') {
            Some((left, right)) => (left, Some(right)),
            None => (trimmed, None),
        };
        let parts: Vec<&str> = ids.split(':').collect();
        let (vendor, product) = match parts.as_slice() {
            [vendor, product] => (*vendor, *product),
            // Also accept `bus:addr:vendor:product` from `boxcraft-cli devices`.
            [bus, addr, vendor, product]
                if location.is_none() && bus.parse::<u16>().is_ok() && addr.parse::<u16>().is_ok() =>
            {
                (*vendor, *product)
            }
            _ => {
                return Err(
                    "Use vendor:product (for example 046d:c52b), vendor:product@bus-port (046d:c52b@1-2.1), or a device ID from `devices`."
                        .into(),
                );
            }
        };
        let (bus, port) = match location {
            Some(loc) => {
                let Some((bus_str, port_str)) = loc.split_once('-') else {
                    return Err("Use @bus-port after vendor:product, for example 046d:c52b@1-2.1.".into());
                };
                let bus: u16 = bus_str.parse().map_err(|_| "USB bus number must be a positive integer.".to_owned())?;
                (Some(bus), Some(port_str.to_owned()))
            }
            None => (None, None),
        };
        let device = Self {
            vendor: vendor.to_ascii_lowercase(),
            product: product.to_ascii_lowercase(),
            bus,
            port,
            label: String::new(),
        };
        device.validate().map_err(|e| e.to_string())?;
        Ok(device)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_validates_and_rejects_duplicate_or_malformed_usb_devices() {
        let by_id: UsbDevice = "046D:C52B".parse().unwrap();
        assert_eq!(by_id.spec(), "046d:c52b");
        assert_eq!(by_id.qdev_id(), "usb-046d-c52b");
        assert_eq!(by_id.vendor_id(), Some(0x046d));
        assert_eq!(by_id.product_id(), Some(0xc52b));

        let by_port: UsbDevice = "1050:0407@2-1.3".parse().unwrap();
        assert_eq!(by_port.bus, Some(2));
        assert_eq!(by_port.port.as_deref(), Some("1.3"));
        assert_eq!(by_port.spec(), "1050:0407@2-1.3");
        assert_eq!(by_port.qdev_id(), "usb-1050-0407-b2-1_3");

        let from_devices: UsbDevice = "3:7:aaaa:0001".parse().unwrap();
        assert_eq!(from_devices.spec(), "aaaa:0001");

        // Duplicates are rejected case-insensitively, while different ports on the same VID:PID are distinct.
        assert!(
            UsbDevice::validate_all(&[by_id.clone(), UsbDevice { vendor: "046D".into(), ..by_id.clone() }]).is_err()
        );
        let other_port: UsbDevice = "1050:0407@2-1.4".parse().unwrap();
        assert!(UsbDevice::validate_all(&[by_id.clone(), by_port.clone(), other_port]).is_ok());

        for bad in ["046d", "046g:c52b", "046d:c52b@0-1", "046d:c52b@1-a", "046d:c52b@1-1..2", "046d:c52b@1"] {
            assert!(bad.parse::<UsbDevice>().is_err(), "{bad}");
        }
        let partial =
            UsbDevice { vendor: "046d".into(), product: "c52b".into(), bus: Some(1), port: None, label: String::new() };
        assert!(partial.validate().is_err());
        let too_many: Vec<_> = (0..=UsbDevice::MAX_PER_MACHINE)
            .map(|i| UsbDevice {
                vendor: "046d".into(),
                product: format!("{i:04x}"),
                bus: None,
                port: None,
                label: String::new(),
            })
            .collect();
        assert!(UsbDevice::validate_all(&too_many).is_err());
    }
}
