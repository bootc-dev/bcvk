//! Domain XML generation and management utilities
//!
//! This module provides utilities for generating libvirt domain XML configurations
//! for bootc containers, inspired by the podman-bootc domain builder pattern.

use crate::arch::ArchConfig;
use crate::common_opts::DEFAULT_MEMORY_USER_STR;
use crate::libvirt::run::FirmwareType;
use crate::run_ephemeral::{default_vcpus, IGNITION_SERIAL_NAME};
use crate::xml_utils::XmlWriter;
use color_eyre::{eyre::eyre, Result};
use std::collections::HashMap;
use uuid::Uuid;

/// Configuration for a virtiofs filesystem mount
#[derive(Debug, Clone)]
pub struct VirtiofsFilesystem {
    /// Host directory to share
    pub source_dir: String,
    /// Unique tag identifier for the filesystem
    pub tag: String,
    /// Whether the filesystem is read-only
    pub readonly: bool,
}

/// Metadata element listing the serials of the disks added with
/// [`DomainBuilder::with_extra_disk`], joined by [`EXTRA_DISK_SERIALS_SEPARATOR`]
///
/// This is how bcvk tells those disks apart from the others in the domain
/// XML, e.g. to remove their images with the VM.
pub(crate) const EXTRA_DISK_SERIALS_METADATA: &str = "bootc:extra-disk-serials";

/// Separator of the serials in [`EXTRA_DISK_SERIALS_METADATA`], which therefore
/// must not occur in them
pub(crate) const EXTRA_DISK_SERIALS_SEPARATOR: char = ',';

/// A disk attached with [`DomainBuilder::with_extra_disk`]
#[derive(Debug)]
struct ExtraDisk {
    /// Path of the qcow2 image
    path: String,
    /// virtio-blk serial, so the guest finds it at `/dev/disk/by-id/virtio-SERIAL`
    serial: String,
}

/// Configuration for firmware debug log output
#[derive(Debug, Clone)]
pub enum FirmwareLogOutput {
    /// Write firmware log to a file on the host
    #[allow(dead_code)]
    File(String),
    /// Make firmware log available via virsh console (pty)
    Console,
}

/// Builder for creating libvirt domain XML configurations
#[derive(Debug)]
pub struct DomainBuilder {
    name: Option<String>,
    uuid: Option<String>,
    memory: Option<u64>, // in MB
    vcpus: Option<u32>,
    disk_path: Option<String>,
    transient_disk: bool,        // Use transient disk with temporary overlay
    extra_disks: Vec<ExtraDisk>, // qcow2 disks attached after the boot disk
    network: Option<String>,
    graphical_console: bool,
    kernel_args: Option<String>,
    metadata: HashMap<String, String>,
    qemu_args: Vec<String>,
    virtiofs_filesystems: Vec<VirtiofsFilesystem>,
    firmware: Option<FirmwareType>,
    tpm: bool,
    ovmf_code_path: Option<String>, // Custom OVMF_CODE path for secure boot
    ovmf_code_format: Option<String>, // Format of OVMF_CODE (raw, qcow2)
    nvram_path: Option<String>,     // NVRAM file with enrolled keys
    nvram_format: Option<String>,   // Format of the NVRAM file (raw, qcow2)
    firmware_log: Option<FirmwareLogOutput>, // OVMF debug log output via isa-debugcon
    virtio_console_log: Option<String>, // Virtio console log file path (hvc0 — OS/journald)
    serial_console_log: Option<String>, // Serial console log file path (ttyS0 — UEFI/bootloader)
    fw_cfg_entries: Vec<(String, String)>, // fw_cfg entries (name, file_path)
    ignition_disk_path: Option<String>, // Path to Ignition config for virtio-blk injection
    journal_channel_file: Option<String>, // virtserialport "org.bcvk.journal" → host file (append)
    journal_initrd_channel_file: Option<String>, // virtserialport "org.bcvk.journal.initrd" → host file (append)
}

impl Default for DomainBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl DomainBuilder {
    /// Create a new domain builder
    pub fn new() -> Self {
        Self {
            name: None,
            uuid: None,
            memory: None,
            vcpus: None,
            disk_path: None,
            transient_disk: false,
            extra_disks: Vec::new(),
            network: None,
            graphical_console: false,
            kernel_args: None,
            metadata: HashMap::new(),
            qemu_args: Vec::new(),
            virtiofs_filesystems: Vec::new(),
            firmware: None, // Defaults to UEFI
            tpm: true,      // Default to enabled
            ovmf_code_path: None,
            ovmf_code_format: None,
            nvram_path: None,
            nvram_format: None,
            firmware_log: None,
            virtio_console_log: None,
            serial_console_log: None,
            fw_cfg_entries: Vec::new(),
            ignition_disk_path: None,
            journal_channel_file: None,
            journal_initrd_channel_file: None,
        }
    }

    /// Set domain name
    pub fn with_name(mut self, name: &str) -> Self {
        self.name = Some(name.to_string());
        self
    }

    /// Set memory in MB
    pub fn with_memory(mut self, memory_mb: u64) -> Self {
        self.memory = Some(memory_mb);
        self
    }

    /// Set number of vCPUs
    pub fn with_vcpus(mut self, vcpus: u32) -> Self {
        self.vcpus = Some(vcpus);
        self
    }

    /// Set disk path
    pub fn with_disk(mut self, disk_path: &str) -> Self {
        self.disk_path = Some(disk_path.to_string());
        self
    }

    /// Enable transient disk (creates temporary overlay, base disk opened read-only)
    pub fn with_transient_disk(mut self, transient: bool) -> Self {
        self.transient_disk = transient;
        self
    }

    /// Attach a qcow2 disk after the boot disk with the given virtio-blk serial
    ///
    /// The serial is recorded in the [`EXTRA_DISK_SERIALS_METADATA`] metadata,
    /// so it must not contain [`EXTRA_DISK_SERIALS_SEPARATOR`].
    pub fn with_extra_disk(mut self, disk_path: &str, serial: &str) -> Self {
        debug_assert!(!serial.contains(EXTRA_DISK_SERIALS_SEPARATOR));
        self.extra_disks.push(ExtraDisk {
            path: disk_path.to_string(),
            serial: serial.to_string(),
        });
        self
    }

    /// Set network configuration
    pub fn with_network(mut self, network: &str) -> Self {
        self.network = Some(network.to_string());
        self
    }

    /// Enable graphical console (SPICE) for virt-manager access
    pub fn with_graphical_console(mut self) -> Self {
        self.graphical_console = true;
        self
    }

    /// Set kernel arguments for direct boot
    #[allow(dead_code)]
    pub fn with_kernel_args(mut self, kernel_args: &str) -> Self {
        self.kernel_args = Some(kernel_args.to_string());
        self
    }

    /// Add metadata key-value pair
    pub fn with_metadata(mut self, key: &str, value: &str) -> Self {
        self.metadata.insert(key.to_string(), value.to_string());
        self
    }

    /// Add QEMU command line arguments
    pub fn with_qemu_args(mut self, args: Vec<String>) -> Self {
        self.qemu_args = args;
        self
    }

    /// Add a virtiofs filesystem mount
    pub fn with_virtiofs_filesystem(mut self, filesystem: VirtiofsFilesystem) -> Self {
        self.virtiofs_filesystems.push(filesystem);
        self
    }

    /// Set firmware type (defaults to uefi-secure)
    pub fn with_firmware(mut self, firmware: FirmwareType) -> Self {
        self.firmware = Some(firmware);
        self
    }

    /// Enable TPM 2.0 support using swtpm
    pub fn with_tpm(mut self, tpm: bool) -> Self {
        self.tpm = tpm;
        self
    }

    /// Set custom OVMF_CODE path and format for secure boot
    ///
    /// Format must be specified (either "raw" or "qcow2") and should come from
    /// the QEMU firmware interop JSON descriptors.
    pub fn with_ovmf_code_path(mut self, path: &str, format: &str) -> Self {
        self.ovmf_code_path = Some(path.to_string());
        self.ovmf_code_format = Some(format.to_string());
        self
    }

    /// Set the NVRAM file path and format, e.g. with enrolled secure boot keys
    ///
    /// The file is used as is, and removed by `virsh undefine --nvram`.
    /// Format must be specified (either "raw" or "qcow2") and should come from
    /// the QEMU firmware interop JSON descriptors.
    pub fn with_nvram(mut self, path: &str, format: &str) -> Self {
        self.nvram_path = Some(path.to_string());
        self.nvram_format = Some(format.to_string());
        self
    }

    /// Enable firmware debug log output via isa-debugcon (x86_64 only)
    ///
    /// This captures OVMF/EDK2 DEBUG() output which is useful for debugging
    /// Secure Boot failures and other firmware issues. The log is available
    /// on IO port 0x402.
    ///
    /// Options:
    /// - `FirmwareLogOutput::File(path)` - Write to a file on the host
    /// - `FirmwareLogOutput::Console` - Access via `virsh console <domain> serial1`
    #[allow(dead_code)]
    pub fn with_firmware_log(mut self, output: FirmwareLogOutput) -> Self {
        self.firmware_log = Some(output);
        self
    }

    /// Log virtio console output (OS/journald on hvc0) to the given host file.
    pub fn with_virtio_console_log(mut self, path: &str) -> Self {
        self.virtio_console_log = Some(path.to_string());
        self
    }

    /// Log serial console output (UEFI/bootloader on ttyS0) to the given host file.
    pub fn with_serial_console_log(mut self, path: &str) -> Self {
        self.serial_console_log = Some(path.to_string());
        self
    }

    /// Add a fw_cfg entry for passing config files to the guest
    ///
    /// This is used for Ignition config injection on x86_64/aarch64.
    /// The entry will be converted to a QEMU commandline argument in the domain XML.
    pub fn add_fw_cfg(mut self, name: String, file_path: String) -> Self {
        self.fw_cfg_entries.push((name, file_path));
        self
    }

    /// Set Ignition config disk path for virtio-blk injection (s390x/ppc64le)
    pub fn with_ignition_disk(mut self, disk_path: String) -> Self {
        self.ignition_disk_path = Some(disk_path);
        self
    }

    /// Stream the guest's `org.bcvk.journal` virtserialport to a host file (append mode).
    ///
    /// Emits a `<channel type='file'>` element in the domain XML, which libvirt attaches
    /// to the existing virtio-serial controller.  No extra QEMU args are needed.
    pub fn with_journal_channel_file(mut self, path: &str) -> Self {
        self.journal_channel_file = Some(path.to_string());
        self
    }

    /// Stream the guest's `org.bcvk.journal.initrd` virtserialport to a host file (append mode).
    /// Captures journal output from the initrd phase.
    pub fn with_journal_initrd_channel_file(mut self, path: &str) -> Self {
        self.journal_initrd_channel_file = Some(path.to_string());
        self
    }

    /// Build the domain XML
    pub fn build_xml(self) -> Result<String> {
        let name = self.name.ok_or_else(|| eyre!("Domain name is required"))?;
        let memory = self.memory.unwrap_or_else(|| {
            crate::utils::parse_memory_to_mb(DEFAULT_MEMORY_USER_STR)
                .unwrap()
                .into()
        });
        let vcpus = self.vcpus.unwrap_or_else(default_vcpus);
        let uuid = self.uuid.unwrap_or_else(|| Uuid::new_v4().to_string());

        // Detect architecture configuration
        let arch_config = ArchConfig::detect()?;

        let mut writer = XmlWriter::new();

        // Root domain element
        let domain_attrs = if self.qemu_args.is_empty() && self.fw_cfg_entries.is_empty() {
            vec![("type", "kvm")]
        } else {
            vec![
                ("type", "kvm"),
                ("xmlns:qemu", "http://libvirt.org/schemas/domain/qemu/1.0"),
            ]
        };
        writer.start_element("domain", &domain_attrs)?;

        // Basic domain information
        writer.write_text_element("name", &name)?;
        writer.write_text_element("uuid", &uuid)?;
        writer.write_text_element_with_attrs("memory", &memory.to_string(), &[("unit", "MiB")])?;
        writer.write_text_element_with_attrs(
            "currentMemory",
            &memory.to_string(),
            &[("unit", "MiB")],
        )?;
        writer.write_text_element("vcpu", &vcpus.to_string())?;

        // OS section with firmware configuration
        let use_uefi = self.firmware != Some(FirmwareType::Bios);
        let secure_boot = use_uefi
            && (self.firmware == Some(FirmwareType::UefiSecure) || self.ovmf_code_path.is_some());
        let insecure_boot = self.firmware == Some(FirmwareType::UefiInsecure);

        // Don't use firmware="efi" when we have custom OVMF paths (secure boot with custom keys)
        // because firmware="efi" and explicit <loader> paths are mutually exclusive
        let os_attributes = (use_uefi && self.ovmf_code_path.is_none())
            .then_some([("firmware", "efi")].as_slice())
            .unwrap_or_default();
        writer.start_element("os", os_attributes)?;

        // For secure boot on x86_64, we may need a specific machine type with SMM
        let machine_type = if secure_boot && arch_config.arch == "x86_64" {
            "q35" // Modern libvirt will handle SMM automatically with q35
        } else {
            arch_config.machine
        };

        writer.write_text_element_with_attrs(
            "type",
            &arch_config.os_type,
            &[("arch", &arch_config.arch), ("machine", machine_type)],
        )?;

        if use_uefi {
            if let Some(ref ovmf_code) = self.ovmf_code_path {
                // Use custom OVMF_CODE path for secure boot
                // Format is required and comes from QEMU firmware interop JSON descriptors
                let code_format = self
                    .ovmf_code_format
                    .as_deref()
                    .expect("ovmf_code_format must be set when ovmf_code_path is set");
                let mut loader_attrs = vec![
                    ("readonly", "yes"),
                    ("type", "pflash"),
                    ("format", code_format),
                ];
                if secure_boot {
                    loader_attrs.push(("secure", "yes"));
                }
                writer.write_text_element_with_attrs("loader", ovmf_code, &loader_attrs)?;

                // Add NVRAM element if a path is specified
                if let Some(ref nvram_path) = self.nvram_path {
                    // Format is required and comes from QEMU firmware interop JSON descriptors
                    let nvram_fmt = self
                        .nvram_format
                        .as_deref()
                        .expect("nvram_format must be set when nvram_path is set");
                    writer.write_text_element_with_attrs(
                        "nvram",
                        nvram_path,
                        &[("format", nvram_fmt)],
                    )?;
                }
            } else if secure_boot {
                // Let libvirt auto-select firmware for secure boot
                writer.write_empty_element("loader", &[("secure", "yes")])?;
            } else if insecure_boot {
                // Explicitly disable secure boot for uefi-insecure
                writer.write_empty_element("loader", &[("secure", "no")])?;
            }
        }

        writer.write_empty_element("boot", &[("dev", "hd")])?;

        // Add kernel arguments if specified (for direct boot)
        if let Some(ref kargs) = self.kernel_args {
            writer.write_text_element("cmdline", kargs)?;
        }

        writer.end_element("os")?;

        // Add memory backing for shared memory support (required for virtiofs)
        writer.start_element("memoryBacking", &[])?;
        writer.write_empty_element("source", &[("type", "memfd")])?;
        writer.write_empty_element("access", &[("mode", "shared")])?;
        writer.end_element("memoryBacking")?;

        // Write features including SMM for secure boot
        writer.start_element("features", &[])?;
        writer.write_empty_element("acpi", &[])?;
        writer.write_empty_element("apic", &[])?;

        // Add x86_64-specific features
        if arch_config.arch == "x86_64" {
            writer.write_empty_element("vmport", &[("state", "off")])?;
            // Add SMM support for secure boot on x86_64
            if secure_boot {
                writer.write_empty_element("smm", &[("state", "on")])?;
            }
        }

        writer.end_element("features")?;

        // Architecture-specific CPU configuration
        writer.write_empty_element("cpu", &[("mode", arch_config.cpu_mode())])?;

        // Clock and lifecycle configuration
        writer.start_element("clock", &[("offset", "utc")])?;
        arch_config.write_timers(&mut writer)?;
        writer.end_element("clock")?;

        writer.write_text_element("on_poweroff", "destroy")?;
        writer.write_text_element("on_reboot", "restart")?;
        writer.write_text_element("on_crash", "destroy")?;

        // Devices section
        writer.start_element("devices", &[])?;

        // Disk
        if let Some(ref disk_path) = self.disk_path {
            // Auto-detect disk format from file extension
            let disk_type = if disk_path.ends_with(".qcow2") {
                "qcow2"
            } else {
                "raw"
            };

            writer.start_element("disk", &[("type", "file"), ("device", "disk")])?;
            writer.write_empty_element("driver", &[("name", "qemu"), ("type", disk_type)])?;
            writer.write_empty_element("source", &[("file", disk_path)])?;
            writer.write_empty_element("target", &[("dev", "vda"), ("bus", "virtio")])?;
            if self.transient_disk {
                // shareBacking='yes' allows multiple VMs to share the backing image
                // Libvirt creates a temporary QCOW2 overlay for writes
                writer.write_empty_element("transient", &[("shareBacking", "yes")])?;
            }
            writer.end_element("disk")?;
        }

        // Extra disks, right after the boot disk. The guest's names for them
        // (/dev/vdX) follow its probe order, so its stable handle on each is
        // the serial: /dev/disk/by-id/virtio-SERIAL.
        for (idx, extra_disk) in self.extra_disks.iter().enumerate() {
            writer.start_element("disk", &[("type", "file"), ("device", "disk")])?;
            writer.write_empty_element("driver", &[("name", "qemu"), ("type", "qcow2")])?;
            writer.write_empty_element("source", &[("file", &extra_disk.path)])?;
            writer.write_empty_element(
                "target",
                &[("dev", &virtio_disk_target(idx + 1)), ("bus", "virtio")],
            )?;
            writer.write_text_element("serial", &extra_disk.serial)?;
            writer.end_element("disk")?;
        }

        // Ignition config disk (virtio-blk with serial="ignition" for s390x/ppc64le)
        if let Some(ref ignition_disk) = self.ignition_disk_path {
            let target_dev = virtio_disk_target(self.extra_disks.len() + 1);
            writer.start_element("disk", &[("type", "file"), ("device", "disk")])?;
            writer.write_empty_element("driver", &[("name", "qemu"), ("type", "raw")])?;
            writer.write_empty_element("source", &[("file", ignition_disk)])?;
            writer.write_empty_element("target", &[("dev", &target_dev), ("bus", "virtio")])?;
            writer.write_text_element("serial", IGNITION_SERIAL_NAME)?;
            writer.write_empty_element("readonly", &[])?;
            writer.end_element("disk")?;
        }

        // Network
        let network_config = self.network.as_deref().unwrap_or("default");
        match network_config {
            "none" => {
                // No network interface
            }
            "default" => {
                // Skip explicit network interface - let libvirt use its default behavior
                // This avoids issues when the "default" network doesn't exist
            }
            "user" => {
                // User-mode networking (NAT) - no network name required
                writer.start_element("interface", &[("type", "user")])?;
                writer.write_empty_element("model", &[("type", "virtio")])?;
                writer.end_element("interface")?;
            }
            network if network.starts_with("bridge=") => {
                let bridge_name = network.strip_prefix("bridge=").unwrap();
                writer.start_element("interface", &[("type", "bridge")])?;
                writer.write_empty_element("source", &[("bridge", bridge_name)])?;
                writer.write_empty_element("model", &[("type", "virtio")])?;
                writer.end_element("interface")?;
            }
            _ => {
                // Assume it's a network name
                writer.start_element("interface", &[("type", "network")])?;
                writer.write_empty_element("source", &[("network", network_config)])?;
                writer.write_empty_element("model", &[("type", "virtio")])?;
                writer.end_element("interface")?;
            }
        }

        // Serial console (ttyS0) — platform firmware, bootloader, early kernel.
        // Virtio console (hvc0) — platform-independent; OS and journald write here.
        // Each chardev opens its logfile independently; giving both the same path
        // causes QEMU to return EBUSY on the second open.
        writer.start_element("console", &[("type", "pty")])?;
        if let Some(ref log_path) = self.serial_console_log {
            writer.write_empty_element("log", &[("file", log_path.as_str()), ("append", "on")])?;
        }
        writer.write_empty_element("target", &[("type", "serial")])?;
        writer.end_element("console")?;

        writer.start_element("console", &[("type", "pty")])?;
        if let Some(ref log_path) = self.virtio_console_log {
            writer.write_empty_element("log", &[("file", log_path.as_str()), ("append", "on")])?;
        }
        writer.write_empty_element("target", &[("type", "virtio")])?;
        writer.end_element("console")?;

        // Journal streaming channel: virtserialport named "org.bcvk.journal" backed by a
        // host-side file in append mode.  Libvirt attaches this to the existing
        // virtio-serial controller that it creates for the virtio console above.
        if let Some(ref journal_path) = self.journal_channel_file {
            writer.start_element("channel", &[("type", "file")])?;
            writer.write_empty_element(
                "source",
                &[("path", journal_path.as_str()), ("append", "on")],
            )?;
            writer.start_element(
                "target",
                &[("type", "virtio"), ("name", "org.bcvk.journal")],
            )?;
            writer.end_element("target")?;
            writer.end_element("channel")?;
        }
        if let Some(ref journal_initrd_path) = self.journal_initrd_channel_file {
            writer.start_element("channel", &[("type", "file")])?;
            writer.write_empty_element(
                "source",
                &[("path", journal_initrd_path.as_str()), ("append", "on")],
            )?;
            writer.start_element(
                "target",
                &[("type", "virtio"), ("name", "org.bcvk.journal.initrd")],
            )?;
            writer.end_element("target")?;
            writer.end_element("channel")?;
        }

        // Firmware debug log via isa-debugcon (x86_64 only)
        // This captures OVMF/EDK2 DEBUG() output on IO port 0x402, useful for
        // debugging Secure Boot failures. Access via: virsh console <domain> serial0
        // See: https://libvirt.org/formatdomain.html#serial-port (isa-debug target type)
        if arch_config.arch == "x86_64" {
            if let Some(ref firmware_log) = self.firmware_log {
                let (serial_type, source_path) = match firmware_log {
                    FirmwareLogOutput::Console => ("pty", None),
                    FirmwareLogOutput::File(path) => ("file", Some(path.as_str())),
                };

                writer.start_element("serial", &[("type", serial_type)])?;
                if let Some(path) = source_path {
                    writer.write_empty_element("source", &[("path", path)])?;
                }
                writer.start_element("target", &[("type", "isa-debug"), ("port", "0")])?;
                writer.write_empty_element("model", &[("name", "isa-debugcon")])?;
                writer.end_element("target")?;
                writer.write_empty_element("address", &[("type", "isa"), ("iobase", "0x402")])?;
                writer.end_element("serial")?;
            }
        }

        // Graphical console (SPICE) for virt-manager access
        if self.graphical_console {
            writer.start_element("graphics", &[("type", "spice"), ("autoport", "yes")])?;
            writer.write_empty_element("listen", &[("type", "address")])?;
            writer.end_element("graphics")?;
            writer.start_element("video", &[])?;
            writer.write_empty_element(
                "model",
                &[("type", "virtio"), ("heads", "1"), ("primary", "yes")],
            )?;
            writer.end_element("video")?;
            writer.start_element("channel", &[("type", "spicevmc")])?;
            writer.write_empty_element(
                "target",
                &[("type", "virtio"), ("name", "com.redhat.spice.0")],
            )?;
            writer.end_element("channel")?;
        }

        // Virtiofs filesystems
        for filesystem in &self.virtiofs_filesystems {
            writer.start_element(
                "filesystem",
                &[("type", "mount"), ("accessmode", "passthrough")],
            )?;
            writer.write_empty_element("driver", &[("type", "virtiofs"), ("queue", "1024")])?;
            if filesystem.readonly {
                writer.write_empty_element("readonly", &[])?;
            }
            writer.write_empty_element("source", &[("dir", &filesystem.source_dir)])?;
            writer.write_empty_element("target", &[("dir", &filesystem.tag)])?;
            writer.end_element("filesystem")?;
        }

        // TPM device
        if self.tpm {
            writer.start_element("tpm", &[("model", "tpm-tis")])?;
            writer.write_empty_element("backend", &[("type", "emulator"), ("version", "2.0")])?;
            writer.end_element("tpm")?;
        }

        writer.end_element("devices")?;

        // QEMU commandline section (if we have QEMU args or fw_cfg entries)
        if !self.qemu_args.is_empty() || !self.fw_cfg_entries.is_empty() {
            writer.start_element("qemu:commandline", &[])?;

            // Add fw_cfg entries first
            // Format: -fw_cfg name=<name>,file=<path>
            // Verified working: config accessible at /sys/firmware/qemu_fw_cfg/by_name/<name>/raw
            for (name, file_path) in &self.fw_cfg_entries {
                writer.write_empty_element("qemu:arg", &[("value", "-fw_cfg")])?;
                writer.write_empty_element(
                    "qemu:arg",
                    &[("value", &format!("name={},file={}", name, file_path))],
                )?;
            }

            // Then add other QEMU args
            for arg in &self.qemu_args {
                writer.write_empty_element("qemu:arg", &[("value", arg)])?;
            }
            writer.end_element("qemu:commandline")?;
        }

        // Metadata section
        if !self.metadata.is_empty() || !self.extra_disks.is_empty() {
            writer.start_element("metadata", &[])?;
            writer.start_element(
                "bootc:container",
                &[("xmlns:bootc", "https://github.com/containers/bootc")],
            )?;

            for (key, value) in &self.metadata {
                // Ensure the key has the bootc: prefix
                let element_name = if key.starts_with("bootc:") {
                    key.clone()
                } else {
                    format!("bootc:{}", key)
                };
                // Written from the extra disks themselves below
                if element_name == EXTRA_DISK_SERIALS_METADATA {
                    continue;
                }
                writer.write_text_element(&element_name, value)?;
            }

            if !self.extra_disks.is_empty() {
                let serials = self
                    .extra_disks
                    .iter()
                    .map(|disk| disk.serial.as_str())
                    .collect::<Vec<_>>()
                    .join(&EXTRA_DISK_SERIALS_SEPARATOR.to_string());
                writer.write_text_element(EXTRA_DISK_SERIALS_METADATA, &serials)?;
            }

            writer.end_element("bootc:container")?;
            writer.end_element("metadata")?;
        }

        writer.end_element("domain")?;

        writer.into_string()
    }
}

/// libvirt target name of the virtio disk at `index`: vda, ..., vdz, vdaa, ...
///
/// libvirt requires a target name and orders the disks on the bus by it, but
/// it is not the guest's name for the disk: the guest names virtio disks in
/// the order its kernel probes them, which isn't guaranteed to match. Guests
/// should find a disk by its serial instead.
fn virtio_disk_target(index: usize) -> String {
    let mut suffix = Vec::new();
    let mut n = index + 1;
    while n > 0 {
        n -= 1;
        suffix.push(char::from(b'a' + (n % 26) as u8));
        n /= 26;
    }
    format!("vd{}", suffix.iter().rev().collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basic_domain_xml() {
        let xml = DomainBuilder::new()
            .with_name("test-domain")
            .with_memory(4096)
            .with_vcpus(4)
            .with_disk("/path/to/disk.raw")
            .build_xml()
            .unwrap();

        assert!(xml.contains("<name>test-domain</name>"));
        assert!(xml.contains("<memory unit=\"MiB\">4096</memory>"));
        assert!(xml.contains("<vcpu>4</vcpu>"));
        assert!(xml.contains("source file=\"/path/to/disk.raw\""));

        // Should contain current architecture (detected at runtime)
        let arch = std::env::consts::ARCH;
        assert!(xml.contains(&format!("arch=\"{}\"", arch)));

        // Libvirt will automatically detect the appropriate emulator
    }

    #[test]
    fn test_virtio_disk_target() {
        for (index, expected) in [
            (0, "vda"),
            (1, "vdb"),
            (25, "vdz"),
            (26, "vdaa"),
            (701, "vdzz"),
        ] {
            assert_eq!(virtio_disk_target(index), expected, "index {index}");
        }
    }

    #[test]
    fn test_extra_disks() {
        // (extra disks as (source, serial), ignition disk)
        //   -> expected (source, target dev, serial) after vda, serials metadata
        type Case<'a> = (
            &'a [(&'a str, &'a str)],
            Option<&'a str>,
            &'a [(&'a str, &'a str, &'a str)],
            Option<&'a str>,
        );
        let cases: &[Case] = &[
            (&[], None, &[], None),
            (
                &[],
                Some("/ign.json"),
                &[("/ign.json", "vdb", "ignition")],
                None,
            ),
            (
                &[
                    ("/p/vm_extra-0.qcow2", "var"),
                    ("/p/vm_extra-1.qcow2", "bcvk-extra-1"),
                ],
                None,
                &[
                    ("/p/vm_extra-0.qcow2", "vdb", "var"),
                    ("/p/vm_extra-1.qcow2", "vdc", "bcvk-extra-1"),
                ],
                Some("var,bcvk-extra-1"),
            ),
            (
                &[("/p/vm_extra-0.qcow2", "bcvk-extra-0")],
                Some("/ign.json"),
                &[
                    ("/p/vm_extra-0.qcow2", "vdb", "bcvk-extra-0"),
                    ("/ign.json", "vdc", "ignition"),
                ],
                Some("bcvk-extra-0"),
            ),
        ];
        for (extra_disks, ignition, expected, expected_serials) in cases {
            let mut builder = DomainBuilder::new()
                .with_name("test-extra-disks")
                .with_disk("/p/vm.qcow2");
            for (path, serial) in *extra_disks {
                builder = builder.with_extra_disk(path, serial);
            }
            // Can't override the record of the extra disks
            builder = builder.with_metadata(EXTRA_DISK_SERIALS_METADATA, "bogus");
            if let Some(ignition) = ignition {
                builder = builder.with_ignition_disk(ignition.to_string());
            }
            let xml = builder.build_xml().unwrap();
            let dom = crate::xml_utils::parse_xml_dom(&xml).unwrap();
            let devices = dom.find("devices").unwrap();
            let disks: Vec<_> = devices
                .children
                .iter()
                .filter(|n| n.name == "disk")
                .map(|disk| {
                    let attr = |elem: &str, name: &str| {
                        disk.find(elem)
                            .and_then(|n| n.attributes.get(name))
                            .cloned()
                            .unwrap_or_default()
                    };
                    (
                        attr("source", "file"),
                        attr("target", "dev"),
                        disk.find("serial")
                            .map(|n| n.text_content().to_string())
                            .unwrap_or_default(),
                    )
                })
                .collect();
            let mut want = vec![("/p/vm.qcow2".to_string(), "vda".to_string(), String::new())];
            want.extend(
                expected
                    .iter()
                    .map(|(s, t, n)| (s.to_string(), t.to_string(), n.to_string())),
            );
            assert_eq!(
                disks, want,
                "extra disks {extra_disks:?}, ignition {ignition:?}"
            );
            assert_eq!(
                dom.find(EXTRA_DISK_SERIALS_METADATA)
                    .map(|n| n.text_content()),
                *expected_serials,
                "extra disks {extra_disks:?}"
            );
        }
    }

    #[test]
    fn test_domain_with_metadata() {
        let xml = DomainBuilder::new()
            .with_name("test-domain")
            .with_metadata("bootc:source-image", "quay.io/fedora/fedora-bootc:42")
            .with_metadata("bootc:filesystem", "xfs")
            .build_xml()
            .unwrap();

        assert!(xml.contains("bootc:container"));
        assert!(
            xml.contains("<bootc:source-image>quay.io/fedora/fedora-bootc:42</bootc:source-image>")
        );
        assert!(xml.contains("<bootc:filesystem>xfs</bootc:filesystem>"));
    }

    #[test]
    fn test_network_configurations() {
        // Default network - should not add explicit interface
        let xml = DomainBuilder::new()
            .with_name("test")
            .with_network("default")
            .build_xml()
            .unwrap();
        assert!(!xml.contains("source network=\"default\""));

        // Bridge network
        let xml = DomainBuilder::new()
            .with_name("test")
            .with_network("bridge=virbr0")
            .build_xml()
            .unwrap();
        assert!(xml.contains("source bridge=\"virbr0\""));

        // No network
        let xml = DomainBuilder::new()
            .with_name("test")
            .with_network("none")
            .build_xml()
            .unwrap();
        assert!(!xml.contains("<interface"));
    }

    #[test]
    fn test_graphical_console_configuration() {
        // Test with graphical console enabled
        let xml = DomainBuilder::new()
            .with_name("test")
            .with_graphical_console()
            .build_xml()
            .unwrap();

        assert!(xml.contains("graphics type=\"spice\" autoport=\"yes\""));
        assert!(xml.contains("model type=\"virtio\" heads=\"1\" primary=\"yes\""));
        assert!(xml.contains("channel type=\"spicevmc\""));
        assert!(xml.contains("target type=\"virtio\" name=\"com.redhat.spice.0\""));

        // Test without graphical console (default)
        let xml_no_graphics = DomainBuilder::new()
            .with_name("test-no-graphics")
            .build_xml()
            .unwrap();

        assert!(!xml_no_graphics.contains("<graphics"));
        assert!(!xml_no_graphics.contains("<video"));
        assert!(!xml_no_graphics.contains("spicevmc"));
    }

    #[test]
    fn test_architecture_detection() {
        let xml = DomainBuilder::new()
            .with_name("test-arch")
            .build_xml()
            .unwrap();

        let host_arch = std::env::consts::ARCH;

        // Should contain the correct architecture
        assert!(xml.contains(&format!("arch=\"{}\"", host_arch)));

        // Should contain architecture-appropriate machine type
        match host_arch {
            "x86_64" => {
                assert!(xml.contains("machine=\"q35\""));
                assert!(xml.contains("vmport")); // x86_64-specific feature
                assert!(xml.contains("state=\"off\"")); // vmport should be disabled
            }
            "aarch64" => {
                assert!(xml.contains("machine=\"virt\""));
                assert!(!xml.contains("vmport")); // ARM64 doesn't have vmport
            }
            _ => {
                // Test passes for unsupported architectures (will use defaults)
            }
        }

        // Should contain architecture-specific features and timers
        assert!(xml.contains("<features>"));
        assert!(xml.contains("<acpi/>"));
        assert!(xml.contains("<timer name=\"rtc\""));
    }

    #[test]
    fn test_secure_boot_configuration() {
        let builder = DomainBuilder::new()
            .with_name("test-secure-boot")
            .with_firmware(FirmwareType::UefiSecure);

        let xml = builder.build_xml().unwrap();

        // Should include secure boot loader configuration
        assert!(xml.contains("loader"));
        assert!(xml.contains("secure=\"yes\""));

        // Should use firmware="efi" for UEFI
        assert!(xml.contains("firmware=\"efi\""));

        // Test UEFI insecure (secure boot explicitly disabled)
        let xml_insecure = DomainBuilder::new()
            .with_name("test-uefi-insecure")
            .with_firmware(FirmwareType::UefiInsecure)
            .build_xml()
            .unwrap();

        // Should use libvirt auto firmware selection with secure="no"
        assert!(xml_insecure.contains("firmware=\"efi\""));
        assert!(xml_insecure.contains("secure=\"no\""));
        assert!(!xml_insecure.contains("secure=\"yes\""));

        // Test BIOS firmware (no secure boot)
        let xml_bios = DomainBuilder::new()
            .with_name("test-bios")
            .with_firmware(FirmwareType::Bios)
            .build_xml()
            .unwrap();

        // Should not have firmware="efi" or secure boot settings
        assert!(!xml_bios.contains("firmware=\"efi\""));
        assert!(!xml_bios.contains("secure=\"yes\""));
    }

    #[test]
    fn test_tpm_configuration() {
        // Test TPM enabled (default)
        let xml = DomainBuilder::new()
            .with_name("test-tpm-enabled")
            .build_xml()
            .unwrap();

        // Should include TPM device by default
        assert!(xml.contains("<tpm model=\"tpm-tis\">"));
        assert!(xml.contains("<backend type=\"emulator\" version=\"2.0\"/>"));

        // Test TPM explicitly enabled
        let xml_enabled = DomainBuilder::new()
            .with_name("test-tpm-explicit")
            .with_tpm(true)
            .build_xml()
            .unwrap();

        assert!(xml_enabled.contains("<tpm model=\"tpm-tis\">"));
        assert!(xml_enabled.contains("backend type=\"emulator\""));

        // Test TPM disabled
        let xml_disabled = DomainBuilder::new()
            .with_name("test-tpm-disabled")
            .with_tpm(false)
            .build_xml()
            .unwrap();

        // Should not contain TPM configuration
        assert!(!xml_disabled.contains("<tpm"));
        assert!(!xml_disabled.contains("backend type=\"emulator\""));
    }

    #[test]
    fn test_secure_boot_with_custom_firmware() {
        let xml = DomainBuilder::new()
            .with_name("test-custom-secboot")
            .with_firmware(FirmwareType::UefiSecure)
            .with_ovmf_code_path("/usr/share/edk2/ovmf/OVMF_CODE.secboot.fd", "raw")
            .with_nvram("/var/lib/libvirt/images/custom_VARS.fd", "raw")
            .build_xml()
            .unwrap();

        // Should have custom loader path
        assert!(xml.contains("/usr/share/edk2/ovmf/OVMF_CODE.secboot.fd"));

        // The NVRAM is the custom file itself, not a template libvirt copies
        assert!(
            xml.contains(r#"<nvram format="raw">/var/lib/libvirt/images/custom_VARS.fd</nvram>"#)
        );
        assert!(!xml.contains("template="));

        // Should have secure loader attributes
        assert!(xml.contains("readonly=\"yes\""));
        assert!(xml.contains("type=\"pflash\""));
        assert!(xml.contains("secure=\"yes\""));

        // Should have SMM enabled for x86_64
        if std::env::consts::ARCH == "x86_64" {
            assert!(xml.contains("<smm state=\"on\"/>"));
        }
    }

    #[test]
    fn test_virtiofs_filesystem_configuration() {
        // Test read-write virtiofs filesystem
        let filesystem_rw = VirtiofsFilesystem {
            source_dir: "/host/path".to_string(),
            tag: "testtag".to_string(),
            readonly: false,
        };

        let xml_rw = DomainBuilder::new()
            .with_name("test-virtiofs")
            .with_virtiofs_filesystem(filesystem_rw)
            .build_xml()
            .unwrap();

        assert!(xml_rw.contains("filesystem type=\"mount\" accessmode=\"passthrough\""));
        assert!(xml_rw.contains("driver type=\"virtiofs\" queue=\"1024\""));
        assert!(xml_rw.contains("source dir=\"/host/path\""));
        assert!(xml_rw.contains("target dir=\"testtag\""));
        assert!(!xml_rw.contains("<readonly/>"));

        // Test read-only virtiofs filesystem
        let filesystem_ro = VirtiofsFilesystem {
            source_dir: "/host/storage".to_string(),
            tag: "hoststorage".to_string(),
            readonly: true,
        };

        let xml_ro = DomainBuilder::new()
            .with_name("test-virtiofs-ro")
            .with_virtiofs_filesystem(filesystem_ro)
            .build_xml()
            .unwrap();

        assert!(xml_ro.contains("filesystem type=\"mount\" accessmode=\"passthrough\""));
        assert!(xml_ro.contains("driver type=\"virtiofs\" queue=\"1024\""));
        assert!(xml_ro.contains("<readonly/>"));
        assert!(xml_ro.contains("source dir=\"/host/storage\""));
        assert!(xml_ro.contains("target dir=\"hoststorage\""));
    }

    #[test]
    fn test_domain_xml_console_log() {
        let xml = DomainBuilder::new()
            .with_name("test-console-log")
            .with_memory(2048)
            .with_vcpus(2)
            .with_disk("/tmp/disk.raw")
            .with_virtio_console_log("/var/log/virtio.log")
            .with_serial_console_log("/var/log/serial.log")
            .build_xml()
            .unwrap();

        // Serial log appears before <target type="serial"
        assert_eq!(
            xml.matches(r#"<log file="/var/log/serial.log" append="on"/>"#)
                .count(),
            1,
            "expected exactly one serial log element in:\n{xml}"
        );
        let serial_log_pos = xml.find(r#"<log file="/var/log/serial.log""#).unwrap();
        let serial_target_pos = xml.find(r#"<target type="serial""#).unwrap();
        assert!(
            serial_log_pos < serial_target_pos,
            "serial log must precede serial target"
        );

        // Virtio log appears before <target type="virtio"
        assert_eq!(
            xml.matches(r#"<log file="/var/log/virtio.log" append="on"/>"#)
                .count(),
            1,
            "expected exactly one virtio log element in:\n{xml}"
        );
        let virtio_log_pos = xml.find(r#"<log file="/var/log/virtio.log""#).unwrap();
        let virtio_target_pos = xml.find(r#"<target type="virtio""#).unwrap();
        assert!(
            virtio_log_pos < virtio_target_pos,
            "virtio log must precede virtio target"
        );
    }
}
