//! System facts read under a fixture root (#342).
//!
//! Every fact is read from a file below `root`: `/` in production, a temporary
//! directory in tests. A missing or unreadable file is an absent fact (`None`),
//! never an error. Reads are bounded, no path may leave `root` through a
//! symlink, and nothing is executed.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Largest sysfs attribute read. Attributes hold a few bytes; this is a ceiling.
const SYSFS_ATTR_LIMIT: u64 = 4 * 1024;
/// Largest `/proc/cpuinfo` read. Each logical CPU adds a few KiB, so this is generous.
const CPUINFO_LIMIT: u64 = 8 * 1024 * 1024;
/// Largest `/proc/bus/input/devices` read. Real machines use a few KiB.
const INPUT_DEVICES_LIMIT: u64 = 1024 * 1024;
/// Most entries read from one listing (`power_supply`, `drm`, `pci/devices`, input devices).
const MAX_LISTED: usize = 1024;
/// Largest `os-release` read. The file is a few hundred bytes; this is a ceiling.
const OS_RELEASE_LIMIT: u64 = 64 * 1024;

/// Machine facts. The first four fields are the first slice; the rest were
/// added later and default to empty when absent from older serialised data.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facts {
    pub dmi: Dmi,
    pub cpu: Cpu,
    pub power: Power,
    pub pci_display: Vec<PciDevice>,
    /// Every entry under `sys/class/power_supply`, sorted by name.
    #[serde(default)]
    pub power_supplies: Vec<PowerSupply>,
    /// Every `cardN-CONNECTOR` entry under `sys/class/drm`, sorted by name.
    #[serde(default)]
    pub drm_outputs: Vec<DrmOutput>,
    /// Hypervisor evidence from DMI and `sys/hypervisor/type`.
    #[serde(default)]
    pub virtualization: Virtualization,
    /// Distribution identity from `os-release`.
    #[serde(default)]
    pub os: Os,
}

/// Distribution identity from `etc/os-release`, or `usr/lib/os-release` when
/// the first is absent. Each field is absent when its key is missing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Os {
    /// `ID`, e.g. `ubuntu`.
    pub id: Option<String>,
    /// `ID_LIKE` split on whitespace, e.g. `["debian"]`.
    pub id_like: Option<Vec<String>>,
    /// `VERSION_ID`, e.g. `24.04`.
    pub version_id: Option<String>,
    /// `VERSION_CODENAME`, e.g. `noble`.
    pub codename: Option<String>,
}

/// Identity from `sys/class/dmi/id`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dmi {
    pub sys_vendor: Option<String>,
    pub product_name: Option<String>,
    pub product_version: Option<String>,
    pub board_name: Option<String>,
    /// The SMBIOS chassis type code, as read.
    pub chassis_type: Option<u32>,
    /// The name of `chassis_type`, when the code is known.
    pub chassis_kind: Option<ChassisKind>,
}

/// SMBIOS chassis type names (DMTF DSP0134).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChassisKind {
    Other,
    Unknown,
    Desktop,
    LowProfileDesktop,
    PizzaBox,
    MiniTower,
    Tower,
    Portable,
    Laptop,
    Notebook,
    HandHeld,
    DockingStation,
    AllInOne,
    SubNotebook,
    SpaceSaving,
    LunchBox,
    MainServer,
    Expansion,
    SubChassis,
    BusExpansion,
    PeripheralChassis,
    RaidChassis,
    RackMount,
    SealedCase,
    MultiSystem,
    CompactPci,
    AdvancedTca,
    Blade,
    BladeEnclosure,
    Tablet,
    Convertible,
    Detachable,
    IotGateway,
    EmbeddedPc,
    MiniPc,
    StickPc,
}

impl ChassisKind {
    /// Maps an SMBIOS chassis type code to its name. Unlisted codes give `None`.
    pub fn from_code(code: u32) -> Option<Self> {
        use ChassisKind::*;
        Some(match code {
            1 => Other,
            2 => Unknown,
            3 => Desktop,
            4 => LowProfileDesktop,
            5 => PizzaBox,
            6 => MiniTower,
            7 => Tower,
            8 => Portable,
            9 => Laptop,
            10 => Notebook,
            11 => HandHeld,
            12 => DockingStation,
            13 => AllInOne,
            14 => SubNotebook,
            15 => SpaceSaving,
            16 => LunchBox,
            17 => MainServer,
            18 => Expansion,
            19 => SubChassis,
            20 => BusExpansion,
            21 => PeripheralChassis,
            22 => RaidChassis,
            23 => RackMount,
            24 => SealedCase,
            25 => MultiSystem,
            26 => CompactPci,
            27 => AdvancedTca,
            28 => Blade,
            29 => BladeEnclosure,
            30 => Tablet,
            31 => Convertible,
            32 => Detachable,
            33 => IotGateway,
            34 => EmbeddedPc,
            35 => MiniPc,
            36 => StickPc,
            _ => return None,
        })
    }
}

/// CPU identity from `proc/cpuinfo`. The field names differ on arm64: the
/// vendor is `CPU implementer`, the model is `CPU part`, and the flags are
/// `Features`. Each field takes the first value found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cpu {
    /// x86 `vendor_id`, or arm64 `CPU implementer` (raw hex, e.g. `0x41`).
    pub vendor: Option<String>,
    /// x86 `model name`. arm64 has none.
    pub model_name: Option<String>,
    /// arm64 `CPU part` (raw hex).
    pub cpu_part: Option<String>,
    /// Number of `processor` entries.
    pub logical_count: Option<u32>,
    /// x86 `flags`, or arm64 `Features`, split on whitespace.
    pub flags: Option<BTreeSet<String>>,
    /// The vendor name for an arm64 implementer code published by Arm (`0x41`
    /// is `Arm`). A hex code not in the table stays the raw code. `None` when
    /// `vendor` is not a hex code (x86).
    #[serde(default)]
    pub implementer: Option<String>,
}

/// Battery and lid, from the power supply and ACPI button trees.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Power {
    /// `None` when `sys/class/power_supply` is absent; otherwise whether any
    /// supply has type `Battery`.
    pub battery: Option<bool>,
    /// `None` when `proc/acpi/button/lid` is absent; otherwise whether a lid
    /// entry with a `state` file exists.
    pub lid: Option<bool>,
}

/// A PCI device whose class is a display controller (base class 0x03).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PciDevice {
    /// Directory name under `sys/bus/pci/devices`, e.g. `0000:01:00.0`.
    pub slot: String,
    /// Raw class code, e.g. `0x030000`.
    pub class: String,
    /// Raw vendor id, e.g. `0x10de`.
    pub vendor_id: Option<String>,
    /// Name for NVIDIA, AMD and Intel. `None` for other vendors, which are
    /// reported by `vendor_id` only.
    pub vendor_name: Option<String>,
    /// Raw device id, e.g. `0x25a2`.
    pub device_id: Option<String>,
}

/// Full PCI device entry enumerated from `sys/bus/pci/devices/<slot>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PciDeviceInfo {
    /// Directory name under `sys/bus/pci/devices`, e.g. `0000:01:00.0`.
    pub slot: String,
    /// Raw vendor id, e.g. `0x10de`.
    pub vendor: Option<String>,
    /// Raw device id, e.g. `0x25a2`.
    pub device: Option<String>,
    /// Raw class code, e.g. `0x030000`.
    pub class: Option<String>,
    /// Raw subsystem vendor id, e.g. `0x17aa`.
    pub subsystem_vendor: Option<String>,
    /// Raw subsystem device id, e.g. `0x22f8`.
    pub subsystem_device: Option<String>,
    /// Driver name derived from the `driver` symlink target basename (or bounded file value).
    pub driver: Option<String>,
    /// Name for NVIDIA, AMD and Intel. `None` for other vendors.
    pub vendor_name: Option<String>,
}

/// Counts of DRM connector statuses under `sys/class/drm`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrmSummary {
    /// Total number of `cardN-CONNECTOR` entries.
    pub total: usize,
    /// Connectors with status `connected`.
    pub connected: usize,
    /// Connectors with status `disconnected`.
    pub disconnected: usize,
    /// Connectors with status `unknown` or missing/unrecognized status.
    pub unknown: usize,
}

/// Display-class PCI devices, DRM connector summary, and GPU vendor flags.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gpus {
    /// Display-class (PCI base class `0x03`) devices, sorted by slot.
    pub devices: Vec<PciDeviceInfo>,
    /// Every `cardN-CONNECTOR` entry under `sys/class/drm`, sorted by name.
    pub drm_outputs: Vec<DrmOutput>,
    /// Summary counts over `drm_outputs`.
    pub drm_summary: DrmSummary,
    /// True when any display-class PCI device has vendor NVIDIA (`0x10de`).
    pub nvidia: bool,
    /// True when any display-class PCI device has vendor AMD (`0x1002`).
    pub amd: bool,
    /// True when any display-class PCI device has vendor Intel (`0x8086`).
    pub intel: bool,
    /// True when at least two distinct display-class PCI vendor IDs are present.
    pub hybrid: bool,
}

/// One device stanza parsed from `proc/bus/input/devices`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputDevice {
    /// `N: Name="..."` value.
    pub name: Option<String>,
    /// `P: Phys=...` value.
    pub phys: Option<String>,
    /// `U: Uniq=...` value.
    pub uniq: Option<String>,
    /// `I: Bus=...` value.
    pub bus: Option<String>,
    /// `I: Vendor=...` value.
    pub vendor: Option<String>,
    /// `I: Product=...` value.
    pub product: Option<String>,
    /// Tokens from `H: Handlers=...`.
    pub handlers: Vec<String>,
    /// Raw capability bitmasks from `B: KEY=VALUE` lines.
    pub capabilities: BTreeMap<String, String>,
    /// True when event/capability masks identify a touchpad.
    pub is_touchpad: bool,
    /// True when event/capability masks identify a keyboard.
    pub is_keyboard: bool,
    /// True when event/capability masks identify an ACPI lid switch.
    pub is_lid_switch: bool,
}

/// Deterministic predicate criteria for [`match_facts`].
/// Every `Some(...)` criterion must match (logical AND); `None` fields are ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchCriteria {
    /// Platform label (e.g. `x86`, `x86_64`, `aarch64`, `arm64`, `laptop`, `desktop`, `vm`).
    #[serde(default)]
    pub platform: Option<String>,
    /// CPU architecture (e.g. `x86`, `x86_64`, `amd64`, `aarch64`, `arm64`, `arm`).
    #[serde(default)]
    pub arch: Option<String>,
    /// CPU vendor substring, ASCII case-insensitive (matches `cpu.vendor` or `cpu.implementer`).
    #[serde(default)]
    pub cpu_vendor: Option<String>,
    /// GPU vendor match over `facts.pci_display` (vendor name or hex id, ASCII case-insensitive).
    #[serde(default)]
    pub gpu_vendor: Option<String>,
    /// Laptop classification derived from chassis kind, battery, and lid evidence.
    #[serde(default)]
    pub is_laptop: Option<bool>,
    /// Virtual machine classification from `facts.virtualization.likely_virtual`.
    #[serde(default)]
    pub is_vm: Option<bool>,
    /// Distribution match against `facts.os.id` or `facts.os.id_like` (ASCII case-insensitive exact).
    #[serde(default)]
    pub os_id: Option<String>,
    /// DMI `sys_vendor` substring match, ASCII case-insensitive.
    #[serde(default)]
    pub dmi_vendor: Option<String>,
    /// DMI `product_name`, `product_version`, or `board_name` substring match, ASCII case-insensitive.
    #[serde(default)]
    pub dmi_product: Option<String>,
    /// PCI vendor id or name match over `facts.pci_display`, ASCII case-insensitive.
    #[serde(default)]
    pub pci_vendor: Option<String>,
    /// PCI device id match over `facts.pci_display`, ASCII case-insensitive.
    #[serde(default)]
    pub pci_device: Option<String>,
}

/// Result of evaluating [`MatchCriteria`] against [`Facts`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchResult {
    /// True when every specified criterion matched.
    pub matched: bool,
    /// Names of criteria that matched.
    pub matched_criteria: Vec<String>,
    /// Names of criteria that failed to match.
    pub failed_criteria: Vec<String>,
    /// Architecture inferred from `facts.cpu`.
    pub arch: Option<String>,
    /// Primary platform label inferred from `facts`.
    pub platform: Option<String>,
    /// Laptop classification inferred from chassis kind, battery, and lid.
    pub is_laptop: Option<bool>,
    /// Hypervisor classification from `facts.virtualization.likely_virtual`.
    pub is_vm: Option<bool>,
}

/// One entry under `sys/class/power_supply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerSupply {
    /// Directory name, e.g. `BAT0` or `AC`.
    pub name: String,
    /// The `type` attribute as read, e.g. `Battery`.
    pub supply_type: Option<String>,
    /// `supply_type` when it is a type the kernel documents. Other text is `None`.
    pub kind: Option<SupplyKind>,
    /// Battery only: the `status` attribute when it is a documented state.
    pub status: Option<BatteryStatus>,
    /// Battery only: the `capacity` attribute, 0 to 100. Anything else (a sign,
    /// a fraction, a value over 100) is absent, not clamped.
    pub capacity: Option<u8>,
    /// Battery only: the `present` attribute, `1` true and `0` false.
    pub present: Option<bool>,
}

/// Power supply types from the kernel's `power_supply` sysfs ABI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupplyKind {
    Unknown,
    Battery,
    Ups,
    Mains,
    Usb,
    UsbDcp,
    UsbCdp,
    UsbAca,
    UsbC,
    UsbPd,
    UsbPdDrp,
    BrickId,
    Wireless,
}

impl SupplyKind {
    /// Maps the kernel's type name (case-sensitive, as the kernel writes it).
    pub fn from_name(name: &str) -> Option<Self> {
        use SupplyKind::*;
        Some(match name {
            "Unknown" => Unknown,
            "Battery" => Battery,
            "UPS" => Ups,
            "Mains" => Mains,
            "USB" => Usb,
            "USB_DCP" => UsbDcp,
            "USB_CDP" => UsbCdp,
            "USB_ACA" => UsbAca,
            "USB_C" => UsbC,
            "USB_PD" => UsbPd,
            "USB_PD_DRP" => UsbPdDrp,
            "BrickID" => BrickId,
            "Wireless" => Wireless,
            _ => return None,
        })
    }
}

/// Battery `status` values from the kernel's `power_supply` sysfs ABI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatteryStatus {
    Unknown,
    Charging,
    Discharging,
    NotCharging,
    Full,
}

impl BatteryStatus {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "Unknown" => Self::Unknown,
            "Charging" => Self::Charging,
            "Discharging" => Self::Discharging,
            "Not charging" => Self::NotCharging,
            "Full" => Self::Full,
            _ => return None,
        })
    }
}

/// One `cardN-CONNECTOR` entry under `sys/class/drm`, such as `card0-eDP-1`.
/// The card and render nodes are not outputs and are not listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrmOutput {
    /// Directory name, e.g. `card0-eDP-1`.
    pub name: String,
    /// The connector part, e.g. `eDP-1` or `HDMI-A-1`.
    pub connector: String,
    /// The `status` attribute.
    pub status: Option<DrmStatus>,
    /// The `enabled` attribute: `enabled` true, `disabled` false, else absent.
    pub enabled: Option<bool>,
}

/// Connector `status` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrmStatus {
    Connected,
    Disconnected,
    Unknown,
}

impl DrmStatus {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "connected" => Self::Connected,
            "disconnected" => Self::Disconnected,
            "unknown" => Self::Unknown,
            _ => return None,
        })
    }
}

/// Virtual machine hint from files only. Nothing is executed, so this never
/// asks `systemd-detect-virt`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Virtualization {
    /// The hypervisor name from the identifier table, for the first match.
    pub hypervisor: Option<String>,
    /// `sys/hypervisor/type` as read (Xen sets it; it also appears on a Xen host).
    pub hypervisor_type: Option<String>,
    /// Each piece of evidence, e.g. `sys_vendor contains "QEMU"`.
    pub evidence: Vec<String>,
    /// `Some(true)` with any evidence. `Some(false)` when DMI identity was
    /// read, matched nothing and `sys/hypervisor/type` is absent. `None` when
    /// there is no DMI identity and no hypervisor file. The table is not
    /// exhaustive, so `Some(false)` does not prove bare metal.
    pub likely_virtual: Option<bool>,
}

/// Well-known hypervisor identifiers: (DMI field, identifier, hypervisor name).
/// An identifier matches when the field contains it, ignoring ASCII case. The
/// list is short and not exhaustive; a hypervisor not listed gives no DMI evidence.
const HYPERVISOR_IDENTIFIERS: &[(&str, &str, &str)] = &[
    ("sys_vendor", "QEMU", "QEMU"),
    ("sys_vendor", "VMware", "VMware"),
    ("product_name", "VMware Virtual Platform", "VMware"),
    ("sys_vendor", "innotek GmbH", "VirtualBox"),
    ("product_name", "VirtualBox", "VirtualBox"),
    ("product_name", "Virtual Machine", "Hyper-V"),
    ("sys_vendor", "Xen", "Xen"),
    ("sys_vendor", "Parallels", "Parallels"),
    ("sys_vendor", "Bochs", "Bochs"),
    ("sys_vendor", "Amazon EC2", "Amazon EC2"),
    (
        "product_name",
        "Google Compute Engine",
        "Google Compute Engine",
    ),
];

/// Reads every fact below `root`. Facts that cannot be read are `None` (or an
/// empty list). If `root` does not exist, every fact is absent.
pub fn facts(root: &Path) -> Facts {
    let Ok(root) = fs::canonicalize(root) else {
        return Facts::default();
    };
    let dmi = dmi(&root);
    let virtualization = virtualization(&root, &dmi);
    Facts {
        dmi,
        cpu: cpu(&root),
        power: Power {
            battery: battery(&root),
            lid: lid(&root),
        },
        pci_display: pci_display(&root),
        power_supplies: power_supplies(&root),
        drm_outputs: drm_outputs(&root),
        virtualization,
        os: os_release(&root),
    }
}

/// Enumerates all PCI devices under `sys/bus/pci/devices` below `root`, sorted by slot.
/// Symlinks leaving `root` are refused and missing files become `None`.
pub fn pci_devices(root: &Path) -> Vec<PciDeviceInfo> {
    let Ok(root) = fs::canonicalize(root) else {
        return Vec::new();
    };
    pci_devices_in_canonical(&root)
}

/// Summarizes display-class PCI devices, DRM connectors, and GPU vendor flags below `root`.
pub fn gpus(root: &Path) -> Gpus {
    let Ok(root) = fs::canonicalize(root) else {
        return Gpus::default();
    };
    let devices: Vec<PciDeviceInfo> = pci_devices_in_canonical(&root)
        .into_iter()
        .filter(|dev| {
            dev.class
                .as_deref()
                .and_then(parse_hex)
                .is_some_and(|code| (code >> 16) == 0x03)
        })
        .collect();
    let drm_outputs = drm_outputs(&root);
    let mut drm_summary = DrmSummary {
        total: drm_outputs.len(),
        ..DrmSummary::default()
    };
    for output in &drm_outputs {
        match output.status {
            Some(DrmStatus::Connected) => drm_summary.connected += 1,
            Some(DrmStatus::Disconnected) => drm_summary.disconnected += 1,
            Some(DrmStatus::Unknown) | None => drm_summary.unknown += 1,
        }
    }
    let mut distinct_vendors = BTreeSet::new();
    let mut nvidia = false;
    let mut amd = false;
    let mut intel = false;
    for dev in &devices {
        if let Some(vendor_id) = dev.vendor.as_deref().and_then(parse_hex) {
            distinct_vendors.insert(vendor_id);
            match vendor_id {
                0x10de => nvidia = true,
                0x1002 => amd = true,
                0x8086 => intel = true,
                _ => {}
            }
        }
    }
    let hybrid = distinct_vendors.len() >= 2;
    Gpus {
        devices,
        drm_outputs,
        drm_summary,
        nvidia,
        amd,
        intel,
        hybrid,
    }
}

/// Parses `proc/bus/input/devices` below `root`. Missing, oversized, or escaping
/// files yield an empty list.
pub fn input_devices(root: &Path) -> Vec<InputDevice> {
    let Ok(root) = fs::canonicalize(root) else {
        return Vec::new();
    };
    let Some(path) = join_checked(&root, &["proc", "bus", "input", "devices"]) else {
        return Vec::new();
    };
    let Some(text) = read_bounded(&path, INPUT_DEVICES_LIMIT) else {
        return Vec::new();
    };
    parse_input_devices(&text)
}

/// Evaluates deterministic predicates in `rules` against `facts`.
/// Every specified (`Some`) criterion must match; an empty `MatchCriteria` matches.
pub fn match_facts(facts: &Facts, rules: &MatchCriteria) -> MatchResult {
    let arch = infer_arch(facts).map(str::to_owned);
    let is_laptop = infer_is_laptop(facts);
    let is_vm = facts.virtualization.likely_virtual;
    let platform = arch.clone().or_else(|| match (is_vm, is_laptop) {
        (Some(true), _) => Some("vm".to_owned()),
        (_, Some(true)) => Some("laptop".to_owned()),
        (_, Some(false)) => Some("desktop".to_owned()),
        _ => None,
    });

    let mut matched_criteria = Vec::new();
    let mut failed_criteria = Vec::new();
    let mut record = |name: &str, ok: bool| {
        if ok {
            matched_criteria.push(name.to_owned());
        } else {
            failed_criteria.push(name.to_owned());
        }
    };

    if let Some(want) = rules.platform.as_deref() {
        record("platform", matches_platform(facts, is_laptop, is_vm, want));
    }
    if let Some(want) = rules.arch.as_deref() {
        record("arch", matches_arch(facts, want));
    }
    if let Some(want) = rules.cpu_vendor.as_deref() {
        let needle = want.to_ascii_lowercase();
        let ok = contains_ci(facts.cpu.vendor.as_deref(), &needle)
            || contains_ci(facts.cpu.implementer.as_deref(), &needle);
        record("cpu_vendor", ok);
    }
    if let Some(want) = rules.gpu_vendor.as_deref() {
        let ok = facts.pci_display.iter().any(|dev| {
            matches_pci_vendor(dev.vendor_id.as_deref(), dev.vendor_name.as_deref(), want)
        });
        record("gpu_vendor", ok);
    }
    if let Some(want) = rules.is_laptop {
        record("is_laptop", is_laptop == Some(want));
    }
    if let Some(want) = rules.is_vm {
        record("is_vm", is_vm == Some(want));
    }
    if let Some(want) = rules.os_id.as_deref() {
        let ok = facts
            .os
            .id
            .as_deref()
            .is_some_and(|id| id.eq_ignore_ascii_case(want))
            || facts
                .os
                .id_like
                .as_deref()
                .is_some_and(|list| list.iter().any(|item| item.eq_ignore_ascii_case(want)));
        record("os_id", ok);
    }
    if let Some(want) = rules.dmi_vendor.as_deref() {
        let needle = want.to_ascii_lowercase();
        record(
            "dmi_vendor",
            contains_ci(facts.dmi.sys_vendor.as_deref(), &needle),
        );
    }
    if let Some(want) = rules.dmi_product.as_deref() {
        let needle = want.to_ascii_lowercase();
        let ok = contains_ci(facts.dmi.product_name.as_deref(), &needle)
            || contains_ci(facts.dmi.product_version.as_deref(), &needle)
            || contains_ci(facts.dmi.board_name.as_deref(), &needle);
        record("dmi_product", ok);
    }
    if let Some(want) = rules.pci_vendor.as_deref() {
        let ok = facts.pci_display.iter().any(|dev| {
            matches_pci_vendor(dev.vendor_id.as_deref(), dev.vendor_name.as_deref(), want)
        });
        record("pci_vendor", ok);
    }
    if let Some(want) = rules.pci_device.as_deref() {
        let ok = facts
            .pci_display
            .iter()
            .any(|dev| hex_eq(dev.device_id.as_deref(), want));
        record("pci_device", ok);
    }

    MatchResult {
        matched: failed_criteria.is_empty(),
        matched_criteria,
        failed_criteria,
        arch,
        platform,
        is_laptop,
        is_vm,
    }
}

/// Checks whether a PCI class code matches a hex prefix filter (with or without `0x`).
pub fn pci_class_matches(class: Option<&str>, filter: &str) -> bool {
    let Some(class) = class else {
        return false;
    };
    let class_hex = strip_hex_prefix(class).to_ascii_lowercase();
    let filter_hex = strip_hex_prefix(filter).to_ascii_lowercase();
    !filter_hex.is_empty()
        && filter_hex.bytes().all(|b| b.is_ascii_hexdigit())
        && class_hex.starts_with(&filter_hex)
}

/// Checks whether a PCI vendor id or name matches a filter (hex with/without `0x`, or name).
pub fn pci_vendor_matches(vendor: Option<&str>, vendor_name: Option<&str>, filter: &str) -> bool {
    matches_pci_vendor(vendor, vendor_name, filter)
}

/// Reads `etc/os-release`, falling back to `usr/lib/os-release`. A file that
/// is missing, unreadable, too large or a symlink leaving `root` is skipped.
fn os_release(root: &Path) -> Os {
    let candidates: [&[&str]; 2] = [&["etc", "os-release"], &["usr", "lib", "os-release"]];
    let text = candidates.iter().find_map(|parts| {
        let path = join_checked(root, parts)?;
        read_bounded(&path, OS_RELEASE_LIMIT)
    });
    text.map(|text| parse_os_release(&text)).unwrap_or_default()
}

/// Parses `KEY=value` lines. Blank lines and `#` comments are skipped, values
/// may be wrapped in one pair of matching quotes, and the first value of each
/// key wins.
fn parse_os_release(text: &str) -> Os {
    let mut os = Os::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = unquote(value.trim());
        match key.trim() {
            "ID" => keep_first(&mut os.id, value),
            "ID_LIKE" if os.id_like.is_none() && !value.is_empty() => {
                os.id_like = Some(value.split_whitespace().map(str::to_owned).collect());
            }
            "VERSION_ID" => keep_first(&mut os.version_id, value),
            "VERSION_CODENAME" => keep_first(&mut os.codename, value),
            _ => {}
        }
    }
    os
}

/// Removes one pair of matching surrounding double or single quotes.
fn unquote(value: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner;
        }
    }
    value
}

fn power_supplies(root: &Path) -> Vec<PowerSupply> {
    let Some(dir) = join_checked(root, &["sys", "class", "power_supply"]) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut supplies: Vec<PowerSupply> = entries
        .take(MAX_LISTED)
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let base = entry.path();
            let supply_type = attr_at(root, &base.join("type"));
            let kind = supply_type.as_deref().and_then(SupplyKind::from_name);
            let is_battery = kind == Some(SupplyKind::Battery);
            Some(PowerSupply {
                name,
                supply_type,
                kind,
                status: is_battery
                    .then(|| attr_at(root, &base.join("status")))
                    .flatten()
                    .and_then(|text| BatteryStatus::from_name(&text)),
                capacity: is_battery
                    .then(|| attr_at(root, &base.join("capacity")))
                    .flatten()
                    .and_then(|text| parse_capacity(&text)),
                present: is_battery
                    .then(|| attr_at(root, &base.join("present")))
                    .flatten()
                    .and_then(|text| parse_flag(&text)),
            })
        })
        .collect();
    supplies.sort_by(|a, b| a.name.cmp(&b.name));
    supplies
}

/// Parses a battery capacity: one to three ASCII digits, at most 100.
fn parse_capacity(text: &str) -> Option<u8> {
    if text.is_empty() || text.len() > 3 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u8>().ok().filter(|value| *value <= 100)
}

/// Parses a sysfs boolean flag: `1` is true, `0` is false, anything else absent.
fn parse_flag(text: &str) -> Option<bool> {
    match text {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

fn drm_outputs(root: &Path) -> Vec<DrmOutput> {
    let Some(dir) = join_checked(root, &["sys", "class", "drm"]) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut outputs: Vec<DrmOutput> = entries
        .take(MAX_LISTED)
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let connector = drm_connector(&name)?.to_owned();
            let base = entry.path();
            Some(DrmOutput {
                status: attr_at(root, &base.join("status"))
                    .and_then(|text| DrmStatus::from_name(&text)),
                enabled: attr_at(root, &base.join("enabled")).and_then(|text| {
                    match text.as_str() {
                        "enabled" => Some(true),
                        "disabled" => Some(false),
                        _ => None,
                    }
                }),
                connector,
                name,
            })
        })
        .collect();
    outputs.sort_by(|a, b| a.name.cmp(&b.name));
    outputs
}

/// The connector part of a `cardN-CONNECTOR` name. Any other name (`card0`,
/// `renderD128`, `version`) gives `None`.
fn drm_connector(name: &str) -> Option<&str> {
    let (digits, connector) = name.strip_prefix("card")?.split_once('-')?;
    let numbered = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    (numbered && !connector.is_empty()).then_some(connector)
}

fn virtualization(root: &Path, dmi: &Dmi) -> Virtualization {
    let mut evidence = Vec::new();
    let mut hypervisor = None;
    let identity = [
        ("sys_vendor", dmi.sys_vendor.as_deref()),
        ("product_name", dmi.product_name.as_deref()),
    ];
    for (field, value) in identity {
        let Some(value) = value else {
            continue;
        };
        for (_, identifier, name) in HYPERVISOR_IDENTIFIERS
            .iter()
            .filter(|(entry_field, _, _)| *entry_field == field)
        {
            if value
                .to_ascii_lowercase()
                .contains(&identifier.to_ascii_lowercase())
            {
                evidence.push(format!("{field} contains \"{identifier}\""));
                if hypervisor.is_none() {
                    hypervisor = Some((*name).to_owned());
                }
            }
        }
    }
    let hypervisor_type = attr(root, &["sys", "hypervisor", "type"]);
    if let Some(text) = &hypervisor_type {
        evidence.push(format!("sys/hypervisor/type is \"{text}\""));
    }
    let likely_virtual = if !evidence.is_empty() {
        Some(true)
    } else if dmi.sys_vendor.is_some() || dmi.product_name.is_some() {
        Some(false)
    } else {
        None
    };
    Virtualization {
        hypervisor,
        hypervisor_type,
        evidence,
        likely_virtual,
    }
}

fn dmi(root: &Path) -> Dmi {
    let chassis_type = attr(root, &["sys", "class", "dmi", "id", "chassis_type"])
        .and_then(|text| text.parse::<u32>().ok());
    Dmi {
        sys_vendor: attr(root, &["sys", "class", "dmi", "id", "sys_vendor"]),
        product_name: attr(root, &["sys", "class", "dmi", "id", "product_name"]),
        product_version: attr(root, &["sys", "class", "dmi", "id", "product_version"]),
        board_name: attr(root, &["sys", "class", "dmi", "id", "board_name"]),
        chassis_type,
        chassis_kind: chassis_type.and_then(ChassisKind::from_code),
    }
}

fn cpu(root: &Path) -> Cpu {
    let Some(path) = join_checked(root, &["proc", "cpuinfo"]) else {
        return Cpu::default();
    };
    let Some(text) = read_bounded(&path, CPUINFO_LIMIT) else {
        return Cpu::default();
    };
    parse_cpuinfo(&text)
}

fn parse_cpuinfo(text: &str) -> Cpu {
    let mut cpu = Cpu::default();
    let mut processors: u32 = 0;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim_start();
        match key.trim() {
            "processor" => processors = processors.saturating_add(1),
            "vendor_id" | "CPU implementer" => keep_first(&mut cpu.vendor, value),
            "model name" => keep_first(&mut cpu.model_name, value),
            "CPU part" => keep_first(&mut cpu.cpu_part, value),
            "flags" | "Features" if cpu.flags.is_none() => {
                cpu.flags = Some(value.split_whitespace().map(str::to_owned).collect());
            }
            _ => {}
        }
    }
    cpu.logical_count = Some(processors);
    cpu.implementer = implementer(cpu.vendor.as_deref());
    cpu
}

/// Names an arm64 implementer code. Only codes Arm publishes in the MIDR
/// implementer table are listed; others are left to the caller as raw codes.
fn implementer(vendor: Option<&str>) -> Option<String> {
    let raw = vendor?;
    let code = parse_hex(raw)?;
    let name = match code {
        0x41 => "Arm",
        0x42 => "Broadcom",
        0x43 => "Cavium",
        0x44 => "Digital Equipment Corporation",
        0x46 => "Fujitsu",
        0x48 => "HiSilicon",
        0x49 => "Infineon",
        0x4e => "NVIDIA",
        0x50 => "Applied Micro",
        0x51 => "Qualcomm",
        0x53 => "Samsung",
        0x56 => "Marvell",
        0x61 => "Apple",
        0x66 => "Faraday",
        0x69 => "Intel",
        0xc0 => "Ampere",
        _ => return Some(raw.to_owned()),
    };
    Some(name.to_owned())
}

fn keep_first(slot: &mut Option<String>, value: &str) {
    if slot.is_none() && !value.is_empty() {
        *slot = Some(value.to_owned());
    }
}

fn battery(root: &Path) -> Option<bool> {
    let dir = join_checked(root, &["sys", "class", "power_supply"])?;
    let mut battery = false;
    for entry in fs::read_dir(&dir).ok()?.flatten() {
        if attr_at(root, &entry.path().join("type")).as_deref() == Some("Battery") {
            battery = true;
        }
    }
    Some(battery)
}

fn lid(root: &Path) -> Option<bool> {
    let dir = join_checked(root, &["proc", "acpi", "button", "lid"])?;
    let mut lid = false;
    for entry in fs::read_dir(&dir).ok()?.flatten() {
        if attr_at(root, &entry.path().join("state")).is_some() {
            lid = true;
        }
    }
    Some(lid)
}

fn pci_display(root: &Path) -> Vec<PciDevice> {
    let Some(dir) = join_checked(root, &["sys", "bus", "pci", "devices"]) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut devices: Vec<PciDevice> = entries
        .flatten()
        .filter_map(|entry| {
            let slot = entry.file_name().into_string().ok()?;
            let base = entry.path();
            let class = attr_at(root, &base.join("class"))?;
            if (parse_hex(&class)? >> 16) != 0x03 {
                return None;
            }
            let vendor_id = attr_at(root, &base.join("vendor"));
            let vendor_name = vendor_id
                .as_deref()
                .and_then(parse_hex)
                .and_then(gpu_vendor_name)
                .map(str::to_owned);
            Some(PciDevice {
                slot,
                class,
                vendor_id,
                vendor_name,
                device_id: attr_at(root, &base.join("device")),
            })
        })
        .collect();
    devices.sort_by(|a, b| a.slot.cmp(&b.slot));
    devices
}

fn pci_devices_in_canonical(root: &Path) -> Vec<PciDeviceInfo> {
    let Some(dir) = join_checked(root, &["sys", "bus", "pci", "devices"]) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut devices: Vec<PciDeviceInfo> = entries
        .take(MAX_LISTED)
        .flatten()
        .filter_map(|entry| {
            let slot = entry.file_name().into_string().ok()?;
            let base = contained(root, &entry.path())?;
            if !base.is_dir() {
                return None;
            }
            let vendor = attr_at(root, &base.join("vendor"));
            let device = attr_at(root, &base.join("device"));
            let class = attr_at(root, &base.join("class"));
            let subsystem_vendor = attr_at(root, &base.join("subsystem_vendor"));
            let subsystem_device = attr_at(root, &base.join("subsystem_device"));
            let driver = read_driver_name(root, &base.join("driver"));
            let vendor_name = vendor
                .as_deref()
                .and_then(parse_hex)
                .and_then(gpu_vendor_name)
                .map(str::to_owned);
            Some(PciDeviceInfo {
                slot,
                vendor,
                device,
                class,
                subsystem_vendor,
                subsystem_device,
                driver,
                vendor_name,
            })
        })
        .collect();
    devices.sort_by(|a, b| a.slot.cmp(&b.slot));
    devices
}

/// Reads a PCI device driver name from the `driver` symlink target basename
/// (or a bounded regular file for non-symlink fixtures). Refuses symlinks that
/// escape `root`, including dangling links whose prefix or `..` exits `root`.
fn read_driver_name(root: &Path, driver_path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(driver_path).ok()?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(driver_path).ok()?;
        let parent = driver_path.parent()?;
        match fs::canonicalize(driver_path) {
            Ok(resolved) => {
                if !resolved.starts_with(root) {
                    return None;
                }
                resolved
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if target.is_absolute() {
                    return None;
                }
                let mut cursor = parent.to_path_buf();
                for comp in target.components() {
                    match comp {
                        Component::CurDir => {}
                        Component::ParentDir => {
                            if !cursor.pop() || !cursor.starts_with(root) {
                                return None;
                            }
                        }
                        Component::Normal(part) => {
                            cursor.push(part);
                            if let Ok(resolved) = fs::canonicalize(&cursor) {
                                if !resolved.starts_with(root) {
                                    return None;
                                }
                            }
                        }
                        Component::Prefix(_) | Component::RootDir => return None,
                    }
                }
                target
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
            }
            Err(_) => None,
        }
    } else if meta.file_type().is_file() {
        attr_at(root, driver_path)
    } else {
        None
    }
}

fn parse_input_devices(text: &str) -> Vec<InputDevice> {
    let mut devices = Vec::new();
    let mut current = InputDevice::default();
    let mut saw_line = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            if saw_line {
                finalize_input_device(&mut current);
                devices.push(current);
                if devices.len() >= MAX_LISTED {
                    return devices;
                }
                current = InputDevice::default();
                saw_line = false;
            }
            continue;
        }
        let Some((tag, rest)) = line.split_once(':') else {
            continue;
        };
        let rest = rest.trim_start();
        saw_line = true;
        match tag.trim() {
            "I" => {
                for token in rest.split_whitespace() {
                    if let Some((key, val)) = token.split_once('=') {
                        match key {
                            "Bus" => keep_first(&mut current.bus, val),
                            "Vendor" => keep_first(&mut current.vendor, val),
                            "Product" => keep_first(&mut current.product, val),
                            _ => {}
                        }
                    }
                }
            }
            "N" => {
                if let Some(val) = rest.strip_prefix("Name=") {
                    keep_first(&mut current.name, unquote(val.trim()));
                }
            }
            "P" => {
                if let Some(val) = rest.strip_prefix("Phys=") {
                    keep_first(&mut current.phys, val.trim());
                }
            }
            "U" => {
                if let Some(val) = rest.strip_prefix("Uniq=") {
                    keep_first(&mut current.uniq, val.trim());
                }
            }
            "H" => {
                if let Some(val) = rest.strip_prefix("Handlers=") {
                    current.handlers = val.split_whitespace().map(str::to_owned).collect();
                }
            }
            "B" => {
                if let Some((key, val)) = rest.split_once('=') {
                    current
                        .capabilities
                        .insert(key.trim().to_owned(), val.trim().to_owned());
                }
            }
            _ => {}
        }
    }
    if saw_line && devices.len() < MAX_LISTED {
        finalize_input_device(&mut current);
        devices.push(current);
    }
    devices
}

fn finalize_input_device(device: &mut InputDevice) {
    let ev = device.capabilities.get("EV").map(String::as_str);
    let key = device.capabilities.get("KEY").map(String::as_str);
    let abs = device.capabilities.get("ABS").map(String::as_str);
    let sw = device.capabilities.get("SW").map(String::as_str);
    let prop = device.capabilities.get("PROP").map(String::as_str);

    // Linux input-event-codes.h constants.
    const EV_KEY: usize = 1;
    const EV_ABS: usize = 3;
    const EV_SW: usize = 5;
    const SW_LID: usize = 0;
    const ABS_X: usize = 0;
    const ABS_Y: usize = 1;
    const ABS_MT_POSITION_X: usize = 53;
    const ABS_MT_POSITION_Y: usize = 54;
    const INPUT_PROP_DIRECT: usize = 1;
    const INPUT_PROP_BUTTONPAD: usize = 2;
    const BTN_TOOL_FINGER: usize = 325;
    const KEY_Q: usize = 16;
    const KEY_ENTER: usize = 28;
    const KEY_A: usize = 30;
    const KEY_Z: usize = 44;
    const KEY_SPACE: usize = 57;

    let has_ev_sw = ev.is_some_and(|m| bitmap_has_bit(m, EV_SW));
    let has_ev_abs = ev.is_some_and(|m| bitmap_has_bit(m, EV_ABS));
    let has_ev_key = ev.is_some_and(|m| bitmap_has_bit(m, EV_KEY));

    // Lid switch: SW_LID bit with EV_SW (or EV omitted in minimal fixtures).
    device.is_lid_switch =
        sw.is_some_and(|m| bitmap_has_bit(m, SW_LID)) && (ev.is_none() || has_ev_sw);

    // Touchpad: EV_ABS + XY (or MT XY) axes, plus BTN_TOOL_FINGER / buttonpad / name hint,
    // excluding direct touchscreens unless BTN_TOOL_FINGER is also set.
    let has_xy = abs.is_some_and(|m| {
        (bitmap_has_bit(m, ABS_X) && bitmap_has_bit(m, ABS_Y))
            || (bitmap_has_bit(m, ABS_MT_POSITION_X) && bitmap_has_bit(m, ABS_MT_POSITION_Y))
    });
    let has_finger = key.is_some_and(|m| bitmap_has_bit(m, BTN_TOOL_FINGER));
    let is_buttonpad = prop.is_some_and(|m| bitmap_has_bit(m, INPUT_PROP_BUTTONPAD));
    let is_direct = prop.is_some_and(|m| bitmap_has_bit(m, INPUT_PROP_DIRECT));
    let name_says_touchpad = device.name.as_deref().is_some_and(|n| {
        let lower = n.to_ascii_lowercase();
        lower.contains("touchpad") || lower.contains("trackpad")
    });
    device.is_touchpad = has_ev_abs
        && has_xy
        && (has_finger || (!is_direct && (is_buttonpad || name_says_touchpad)));

    // Keyboard: EV_KEY plus core alphanumeric/whitespace keys (excludes power buttons,
    // lid switches, mice, and touchpads).
    device.is_keyboard = has_ev_key
        && key.is_some_and(|m| {
            bitmap_has_bit(m, KEY_Q)
                && bitmap_has_bit(m, KEY_A)
                && bitmap_has_bit(m, KEY_Z)
                && bitmap_has_bit(m, KEY_ENTER)
                && bitmap_has_bit(m, KEY_SPACE)
        });
}

/// Tests whether `bit` is set in a Linux `/proc/bus/input/devices` hex bitmap
/// (space-separated 64-bit hex words, most-significant word first).
fn bitmap_has_bit(bitmap: &str, bit: usize) -> bool {
    let words: Vec<&str> = bitmap.split_whitespace().collect();
    let word_idx = bit / 64;
    let bit_in_word = bit % 64;
    let Some(word) = words.len().checked_sub(word_idx + 1).map(|i| words[i]) else {
        return false;
    };
    u64::from_str_radix(word, 16)
        .map(|val| (val & (1u64 << bit_in_word)) != 0)
        .unwrap_or(false)
}

fn infer_arch(facts: &Facts) -> Option<&'static str> {
    if facts.cpu.implementer.is_some() || facts.cpu.cpu_part.is_some() {
        Some("aarch64")
    } else if facts.cpu.vendor.is_some() {
        Some("x86_64")
    } else {
        None
    }
}

fn infer_is_laptop(facts: &Facts) -> Option<bool> {
    use ChassisKind::*;
    if let Some(kind) = facts.dmi.chassis_kind {
        if matches!(
            kind,
            Portable
                | Laptop
                | Notebook
                | HandHeld
                | SubNotebook
                | Tablet
                | Convertible
                | Detachable
        ) {
            return Some(true);
        }
    }
    if facts.power.battery == Some(true) || facts.power.lid == Some(true) {
        return Some(true);
    }
    if facts.dmi.chassis_kind.is_some()
        || facts.power.battery == Some(false)
        || facts.power.lid == Some(false)
    {
        return Some(false);
    }
    None
}

fn matches_arch(facts: &Facts, want: &str) -> bool {
    let Some(arch) = infer_arch(facts) else {
        return false;
    };
    match (arch, want.to_ascii_lowercase().as_str()) {
        ("x86_64", "x86" | "x86_64" | "amd64") => true,
        ("aarch64", "aarch64" | "arm64" | "arm") => true,
        _ => false,
    }
}

fn matches_platform(
    facts: &Facts,
    is_laptop: Option<bool>,
    is_vm: Option<bool>,
    want: &str,
) -> bool {
    if matches_arch(facts, want) {
        return true;
    }
    match want.to_ascii_lowercase().as_str() {
        "laptop" => is_laptop == Some(true),
        "desktop" => is_laptop == Some(false),
        "vm" => is_vm == Some(true),
        "bare_metal" | "bare-metal" => is_vm == Some(false),
        "apple" => {
            facts
                .cpu
                .implementer
                .as_deref()
                .is_some_and(|i| i.eq_ignore_ascii_case("Apple"))
                || contains_ci(facts.dmi.sys_vendor.as_deref(), "apple")
        }
        "nvidia" => {
            facts
                .cpu
                .implementer
                .as_deref()
                .is_some_and(|i| i.eq_ignore_ascii_case("NVIDIA"))
                || facts.pci_display.iter().any(|dev| {
                    matches_pci_vendor(
                        dev.vendor_id.as_deref(),
                        dev.vendor_name.as_deref(),
                        "nvidia",
                    )
                })
        }
        _ => false,
    }
}

fn contains_ci(haystack: Option<&str>, needle_lower: &str) -> bool {
    !needle_lower.is_empty()
        && haystack.is_some_and(|text| text.to_ascii_lowercase().contains(needle_lower))
}

fn strip_hex_prefix(text: &str) -> &str {
    text.strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text)
}

fn hex_eq(actual: Option<&str>, filter: &str) -> bool {
    let Some(actual) = actual else {
        return false;
    };
    let a = strip_hex_prefix(actual);
    let b = strip_hex_prefix(filter);
    !b.is_empty() && b.bytes().all(|c| c.is_ascii_hexdigit()) && a.eq_ignore_ascii_case(b)
}

fn matches_pci_vendor(vendor: Option<&str>, vendor_name: Option<&str>, filter: &str) -> bool {
    if hex_eq(vendor, filter) {
        return true;
    }
    vendor_name.is_some_and(|name| name.eq_ignore_ascii_case(filter))
}

/// The name of the three common GPU vendors. Other ids have no name.
fn gpu_vendor_name(id: u32) -> Option<&'static str> {
    match id {
        0x10de => Some("NVIDIA"),
        0x1002 => Some("AMD"),
        0x8086 => Some("Intel"),
        _ => None,
    }
}

/// Parses a `0x`-prefixed hex id such as a PCI class or vendor code.
fn parse_hex(text: &str) -> Option<u32> {
    u32::from_str_radix(text.strip_prefix("0x")?, 16).ok()
}

/// Joins single-name parts onto `root` and returns the resolved path if it
/// stays inside `root`. A part that is not one plain name (`..`, `/`, a
/// drive prefix) is refused.
fn join_checked(root: &Path, parts: &[&str]) -> Option<PathBuf> {
    let mut path = root.to_path_buf();
    for part in parts {
        let mut comps = Path::new(part).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(name)), None) => path.push(name),
            _ => return None,
        }
    }
    contained(root, &path)
}

/// Resolves `path` through any symlinks and returns it only if the result is
/// still under `root`. Symlinks that lead out of the root are refused.
fn contained(root: &Path, path: &Path) -> Option<PathBuf> {
    let resolved = fs::canonicalize(path).ok()?;
    resolved.starts_with(root).then_some(resolved)
}

/// Reads at most `limit` bytes. A file longer than `limit` is absent.
fn read_bounded(path: &Path, limit: u64) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(limit.checked_add(1)?)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > limit {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Reads a sysfs attribute: one trailing newline removed, empty is absent.
fn attr(root: &Path, parts: &[&str]) -> Option<String> {
    let path = join_checked(root, parts)?;
    sysfs_value(&path)
}

/// Like `attr`, for a path the caller built from a directory listing.
fn attr_at(root: &Path, path: &Path) -> Option<String> {
    let path = contained(root, path)?;
    sysfs_value(&path)
}

/// Alias highlighting the injectable host-fact snapshot consumed by
/// [`HostCapabilityProfile`] resolution (#330).
pub type SysFacts = Facts;

/// Normalized Linux distribution family for cross-distro capability selection (#330).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DistroFamily {
    Arch,
    Debian,
    Fedora,
    Unknown,
}

impl DistroFamily {
    /// Canonical lowercase identifier used in manifest `when.distro_family` rules.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Arch => "arch",
            Self::Debian => "debian",
            Self::Fedora => "fedora",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for DistroFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Normalized primary package manager for a host profile (#330).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageManager {
    Pacman,
    Apt,
    Snap,
    Dnf,
    Unknown,
}

impl PackageManager {
    /// Canonical lowercase identifier used in manifest `when.package_manager` rules.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pacman => "pacman",
            Self::Apt => "apt",
            Self::Snap => "snap",
            Self::Dnf => "dnf",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for PackageManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Normalized service manager for a host profile (#330).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceManager {
    Systemd,
    Unknown,
}

impl ServiceManager {
    /// Canonical lowercase identifier used in manifest `when.service_manager` rules.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Systemd => "systemd",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for ServiceManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Normalized audio stack for a host profile (#330).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioStack {
    Pipewire,
    Pulseaudio,
    Unknown,
}

impl AudioStack {
    /// Canonical lowercase identifier used in manifest `when.audio_stack` rules.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pipewire => "pipewire",
            Self::Pulseaudio => "pulseaudio",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for AudioStack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Normalized display server or compositor for a host profile (#330).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayServer {
    Hyprland,
    Wayland,
    X11,
    Unknown,
}

impl DisplayServer {
    /// Canonical lowercase identifier used in manifest `when.display_server` rules.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hyprland => "hyprland",
            Self::Wayland => "wayland",
            Self::X11 => "x11",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for DisplayServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Normalized notification daemon or frontend for a host profile (#330).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationDaemon {
    Mako,
    Swaync,
    Gnome,
    NotifySend,
    Unknown,
}

impl NotificationDaemon {
    /// Canonical lowercase identifier used in manifest `when.notification_daemon` rules.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mako => "mako",
            Self::Swaync => "swaync",
            Self::Gnome => "gnome",
            Self::NotifySend => "notify_send",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for NotificationDaemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Injectable binary-availability and environment snapshot used to derive a
/// [`HostCapabilityProfile`] without probing the live host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostProbeHints {
    /// Basenames of executables reported present (e.g. `"pacman"`, `"apt-get"`, `"snap"`).
    #[serde(default)]
    pub binaries: BTreeSet<String>,
    /// Environment variables such as `XDG_SESSION_TYPE`, `XDG_CURRENT_DESKTOP`,
    /// `WAYLAND_DISPLAY`, `DISPLAY`, or `HYPRLAND_INSTANCE_SIGNATURE`.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl HostProbeHints {
    /// Creates an empty hint set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds executable basenames to the injected availability set.
    pub fn with_binaries<I, S>(mut self, binaries: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for bin in binaries {
            let trimmed = bin.into().trim().to_owned();
            if !trimmed.is_empty() {
                self.binaries.insert(trimmed);
            }
        }
        self
    }

    /// Adds a single environment key/value pair to the injected snapshot.
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }
}

/// Normalized host capability profile derived strictly from injectable
/// [`Facts`] (and optional [`HostProbeHints`]), never from live host state (#330).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCapabilityProfile {
    /// Lowercased `os-release` `ID`, when present.
    #[serde(default)]
    pub os_id: Option<String>,
    /// Lowercased `os-release` `ID_LIKE` entries, in source order.
    #[serde(default)]
    pub os_id_like: Vec<String>,
    pub distro_family: DistroFamily,
    pub package_manager: PackageManager,
    pub service_manager: ServiceManager,
    pub audio_stack: AudioStack,
    pub display_server: DisplayServer,
    pub notification_daemon: NotificationDaemon,
    /// Executable basenames supplied via [`HostProbeHints`].
    #[serde(default)]
    pub available_binaries: BTreeSet<String>,
}

impl Default for HostCapabilityProfile {
    fn default() -> Self {
        Self {
            os_id: None,
            os_id_like: Vec::new(),
            distro_family: DistroFamily::Unknown,
            package_manager: PackageManager::Unknown,
            service_manager: ServiceManager::Unknown,
            audio_stack: AudioStack::Unknown,
            display_server: DisplayServer::Unknown,
            notification_daemon: NotificationDaemon::Unknown,
            available_binaries: BTreeSet::new(),
        }
    }
}

impl HostCapabilityProfile {
    /// Derives a normalized profile purely from `facts` with no binary/env probing.
    pub fn from_facts(facts: &Facts) -> Self {
        Self::from_facts_with_hints(facts, &HostProbeHints::default())
    }

    /// Derives a normalized profile from `facts` and injectable `hints`.
    /// Nothing in the live filesystem, `$PATH`, or process environment is consulted.
    pub fn from_facts_with_hints(facts: &Facts, hints: &HostProbeHints) -> Self {
        let os_id = facts
            .os
            .id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_ascii_lowercase);
        let os_id_like: Vec<String> = facts
            .os
            .id_like
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|entry| entry.trim().to_ascii_lowercase())
            .filter(|entry| !entry.is_empty())
            .collect();
        let distro_family = detect_distro_family(os_id.as_deref(), &os_id_like);
        let available_binaries: BTreeSet<String> = hints
            .binaries
            .iter()
            .map(|bin| bin.trim())
            .filter(|bin| !bin.is_empty())
            .map(str::to_owned)
            .collect();
        let package_manager = detect_package_manager(distro_family, &available_binaries);
        let service_manager = detect_service_manager(distro_family, &available_binaries);
        let audio_stack = detect_audio_stack(distro_family, &available_binaries);
        let display_server = detect_display_server(
            distro_family,
            os_id.as_deref(),
            &available_binaries,
            &hints.env,
        );
        let notification_daemon = detect_notification_daemon(
            distro_family,
            os_id.as_deref(),
            &available_binaries,
            &hints.env,
        );
        Self {
            os_id,
            os_id_like,
            distro_family,
            package_manager,
            service_manager,
            audio_stack,
            display_server,
            notification_daemon,
            available_binaries,
        }
    }

    /// Reads [`Facts`] strictly below fixture `root` and derives a profile.
    pub fn from_root(root: &Path) -> Self {
        Self::from_facts(&facts(root))
    }

    /// Returns true when the distribution family is recognized.
    pub fn is_supported(&self) -> bool {
        self.distro_family != DistroFamily::Unknown
    }

    /// Returns true when `binary` was supplied in the injected availability set.
    pub fn has_binary(&self, binary: &str) -> bool {
        let trimmed = binary.trim();
        !trimmed.is_empty() && self.available_binaries.contains(trimmed)
    }

    /// Matches `want` (ASCII case-insensitive exact) against `os_id`, `os_id_like`,
    /// or the normalized `distro_family` name.
    pub fn supports_os_id(&self, want: &str) -> bool {
        let want = want.trim();
        if want.is_empty() {
            return false;
        }
        if self
            .os_id
            .as_deref()
            .is_some_and(|id| id.eq_ignore_ascii_case(want))
        {
            return true;
        }
        if self
            .os_id_like
            .iter()
            .any(|id| id.eq_ignore_ascii_case(want))
        {
            return true;
        }
        self.distro_family != DistroFamily::Unknown
            && self.distro_family.as_str().eq_ignore_ascii_case(want)
    }
}

fn detect_distro_family(os_id: Option<&str>, os_id_like: &[String]) -> DistroFamily {
    let classify = |token: &str| match token {
        "arch" | "omarchy" | "manjaro" | "endeavouros" | "cachyos" | "garuda" | "artix" => {
            Some(DistroFamily::Arch)
        }
        "ubuntu" | "debian" | "pop" | "linuxmint" | "elementary" | "kali" | "raspbian" => {
            Some(DistroFamily::Debian)
        }
        "fedora" | "rhel" | "centos" | "rocky" | "almalinux" => Some(DistroFamily::Fedora),
        _ => None,
    };
    if let Some(id) = os_id {
        if let Some(family) = classify(id) {
            return family;
        }
    }
    for like in os_id_like {
        if let Some(family) = classify(like) {
            return family;
        }
    }
    DistroFamily::Unknown
}

fn detect_package_manager(family: DistroFamily, binaries: &BTreeSet<String>) -> PackageManager {
    if binaries.contains("pacman") {
        PackageManager::Pacman
    } else if binaries.contains("apt-get") || binaries.contains("apt") {
        PackageManager::Apt
    } else if binaries.contains("snap") {
        PackageManager::Snap
    } else if binaries.contains("dnf") {
        PackageManager::Dnf
    } else {
        match family {
            DistroFamily::Arch => PackageManager::Pacman,
            DistroFamily::Debian => PackageManager::Apt,
            DistroFamily::Fedora => PackageManager::Dnf,
            DistroFamily::Unknown => PackageManager::Unknown,
        }
    }
}

fn detect_service_manager(family: DistroFamily, binaries: &BTreeSet<String>) -> ServiceManager {
    if binaries.contains("systemctl") {
        ServiceManager::Systemd
    } else {
        match family {
            DistroFamily::Arch | DistroFamily::Debian | DistroFamily::Fedora => {
                ServiceManager::Systemd
            }
            DistroFamily::Unknown => ServiceManager::Unknown,
        }
    }
}

fn detect_audio_stack(family: DistroFamily, binaries: &BTreeSet<String>) -> AudioStack {
    if binaries.contains("wpctl") || binaries.contains("pipewire") {
        AudioStack::Pipewire
    } else if binaries.contains("pactl") || binaries.contains("pulseaudio") {
        AudioStack::Pulseaudio
    } else {
        match family {
            DistroFamily::Arch | DistroFamily::Debian | DistroFamily::Fedora => {
                AudioStack::Pipewire
            }
            DistroFamily::Unknown => AudioStack::Unknown,
        }
    }
}

fn detect_display_server(
    family: DistroFamily,
    os_id: Option<&str>,
    binaries: &BTreeSet<String>,
    env: &BTreeMap<String, String>,
) -> DisplayServer {
    let session_type = nonempty_env(env, "XDG_SESSION_TYPE").map(str::to_ascii_lowercase);
    if nonempty_env(env, "HYPRLAND_INSTANCE_SIGNATURE").is_some()
        || (binaries.contains("hyprctl") && session_type.as_deref() != Some("x11"))
    {
        return DisplayServer::Hyprland;
    }
    if session_type.as_deref() == Some("wayland") || nonempty_env(env, "WAYLAND_DISPLAY").is_some()
    {
        return DisplayServer::Wayland;
    }
    if session_type.as_deref() == Some("x11") || nonempty_env(env, "DISPLAY").is_some() {
        return DisplayServer::X11;
    }
    match (family, os_id) {
        (DistroFamily::Arch, Some("omarchy")) => DisplayServer::Hyprland,
        (DistroFamily::Arch | DistroFamily::Debian | DistroFamily::Fedora, _) => {
            DisplayServer::Wayland
        }
        (DistroFamily::Unknown, _) => DisplayServer::Unknown,
    }
}

fn detect_notification_daemon(
    family: DistroFamily,
    os_id: Option<&str>,
    binaries: &BTreeSet<String>,
    env: &BTreeMap<String, String>,
) -> NotificationDaemon {
    if binaries.contains("makoctl") || binaries.contains("mako") {
        return NotificationDaemon::Mako;
    }
    if binaries.contains("swaync-client") || binaries.contains("swaync") {
        return NotificationDaemon::Swaync;
    }
    let desktop_is_gnome = nonempty_env(env, "XDG_CURRENT_DESKTOP")
        .is_some_and(|desktop| desktop.to_ascii_lowercase().contains("gnome"));
    if desktop_is_gnome || binaries.contains("gnome-shell") {
        return NotificationDaemon::Gnome;
    }
    if binaries.contains("notify-send") {
        return NotificationDaemon::NotifySend;
    }
    match (family, os_id) {
        (DistroFamily::Arch, Some("omarchy")) => NotificationDaemon::Mako,
        (DistroFamily::Debian, Some("ubuntu")) => NotificationDaemon::Gnome,
        (DistroFamily::Arch | DistroFamily::Debian | DistroFamily::Fedora, _) => {
            NotificationDaemon::NotifySend
        }
        (DistroFamily::Unknown, _) => NotificationDaemon::Unknown,
    }
}

fn nonempty_env<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    env.get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

fn sysfs_value(path: &Path) -> Option<String> {
    let text = read_bounded(path, SYSFS_ATTR_LIMIT)?;
    let value = text.strip_suffix('\n').unwrap_or(&text);
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}
