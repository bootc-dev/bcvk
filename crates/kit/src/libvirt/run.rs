//! libvirt run command - run a bootable container as a VM
//!
//! This module provides the core functionality for creating and managing
//! libvirt-based VMs from bootc container images. Supports both persistent
//! VMs (survive shutdown) and transient VMs (disappear on shutdown).

use camino::{Utf8Path, Utf8PathBuf};
use clap::{Parser, ValueEnum};
use color_eyre::eyre::{self, eyre};
use color_eyre::{eyre::Context, Result};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::str::FromStr;
use tracing::{debug, info};

use crate::common_opts::MemoryOpts;
use crate::domain_list::DomainLister;
use crate::install_options::InstallOptions;
use crate::libvirt::domain::VirtiofsFilesystem;
use crate::run_ephemeral::IGNITION_SERIAL_NAME;
use crate::utils::{parse_memory_to_mb, parse_size};
use crate::xml_utils;

/// SSH wait timeout in seconds
const SSH_WAIT_TIMEOUT_SECONDS: u64 = 180;

/// Transport type for updating from host container storage
const UPDATE_FROM_HOST_TRANSPORT: &str = "containers-storage";

/// Most bytes a virtio-blk serial holds (`VIRTIO_BLK_ID_BYTES` in the virtio spec)
const VIRTIO_BLK_ID_BYTES: usize = 20;

/// Serial prefix of an `--extra-disk` given no NAME: the Nth one (from 0) is `bcvk-extra-N`
const EXTRA_DISK_DEFAULT_SERIAL_PREFIX: &str = "bcvk-extra-";

/// Create a virsh command with optional connection URI
pub(super) fn virsh_command(connect_uri: Option<&str>) -> Result<super::virsh::VirshCommand> {
    Ok(super::virsh::VirshCommand::new(connect_uri))
}

/// Run a virsh command and handle errors consistently
pub(crate) fn run_virsh_cmd(connect_uri: Option<&str>, args: &[&str], err_msg: &str) -> Result<()> {
    let output = virsh_command(connect_uri)?
        .args(args)
        .output()
        .with_context(|| format!("Failed to run virsh command: {:?}", args))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(color_eyre::eyre::eyre!("{}: {}", err_msg, stderr));
    }
    Ok(())
}

/// Run a virsh command that returns XML and parse it directly
///
/// This helper function consolidates the common pattern of:
/// 1. Running a virsh command with arguments
/// 2. Checking if the command succeeded
/// 3. Parsing the XML output from the stdout bytes
///
/// # Arguments
/// * `connect_uri` - Optional libvirt connection URI
/// * `args` - Arguments to pass to virsh
///
/// # Returns
/// The parsed XML as an XmlNode
pub fn run_virsh_xml(connect_uri: Option<&str>, args: &[&str]) -> Result<xml_utils::XmlNode> {
    let mut cmd = virsh_command(connect_uri)?;
    cmd.args(args);

    let output = cmd.output().context("Failed to run virsh")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(eyre::eyre!("virsh command failed: {}", stderr));
    }

    // Parse XML directly from bytes
    let xml = std::str::from_utf8(&output.stdout).context("Invalid UTF-8 in virsh output")?;

    xml_utils::parse_xml_dom(xml).context("Failed to parse XML")
}

/// Firmware type for virtual machines
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum FirmwareType {
    /// UEFI with secure boot enabled (default)
    UefiSecure,
    /// UEFI with secure boot explicitly disabled
    UefiInsecure,
    /// Legacy BIOS
    Bios,
}

/// Port mapping from host to VM
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortMapping {
    pub host_port: u16,
    pub guest_port: u16,
}

impl FromStr for PortMapping {
    type Err = color_eyre::Report;

    fn from_str(s: &str) -> Result<Self> {
        let (host_part, guest_part) = s.split_once(':').ok_or_else(|| {
            color_eyre::eyre::eyre!(
                "Invalid port format '{}'. Expected format: host_port:guest_port",
                s
            )
        })?;

        let host_port = host_part.trim().parse::<u16>().map_err(|_| {
            color_eyre::eyre::eyre!(
                "Invalid host port '{}'. Must be a number between 1 and 65535",
                host_part
            )
        })?;

        let guest_port = guest_part.trim().parse::<u16>().map_err(|_| {
            color_eyre::eyre::eyre!(
                "Invalid guest port '{}'. Must be a number between 1 and 65535",
                guest_part
            )
        })?;

        Ok(PortMapping {
            host_port,
            guest_port,
        })
    }
}

impl std::fmt::Display for PortMapping {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host_port, self.guest_port)
    }
}

/// Bind mount from host to VM
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindMount {
    pub host_path: String,
    pub guest_path: String,
}

impl FromStr for BindMount {
    type Err = color_eyre::Report;

    fn from_str(s: &str) -> Result<Self> {
        let (host_part, guest_part) = s.split_once(':').ok_or_else(|| {
            color_eyre::eyre::eyre!(
                "Invalid bind mount format '{}'. Expected format: host_path:guest_path",
                s
            )
        })?;

        let host_path = host_part.trim();
        let guest_path = guest_part.trim();

        if host_path.is_empty() || guest_path.is_empty() {
            return Err(color_eyre::eyre::eyre!(
                "Invalid bind mount format '{}'. Both host path and guest path must be non-empty",
                s
            ));
        }

        Ok(BindMount {
            host_path: host_path.to_string(),
            guest_path: guest_path.to_string(),
        })
    }
}

impl BindMount {
    /// Validate that the bind mount paths are valid
    fn validate(&self) -> Result<()> {
        // Validate that the host path exists
        let host_path_buf = std::path::Path::new(&self.host_path);
        if !host_path_buf.exists() {
            return Err(color_eyre::eyre::eyre!(
                "Host path '{}' does not exist",
                self.host_path
            ));
        }

        if !host_path_buf.is_dir() {
            return Err(color_eyre::eyre::eyre!(
                "Host path '{}' is not a directory",
                self.host_path
            ));
        }

        // Validate that guest path is absolute
        if !self.guest_path.starts_with('/') {
            return Err(color_eyre::eyre::eyre!(
                "Guest path '{}' must be an absolute path",
                self.guest_path
            ));
        }

        Ok(())
    }
}

/// A blank disk to attach, from `--extra-disk SIZE[:NAME]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraDisk {
    /// Size in bytes
    size: u64,
    /// The disk's virtio-blk serial, if given
    name: Option<String>,
}

impl FromStr for ExtraDisk {
    type Err = color_eyre::Report;

    fn from_str(s: &str) -> Result<Self> {
        let (size, name) = match s.split_once(':') {
            Some((size, name)) => (size, Some(name)),
            None => (s, None),
        };
        let bytes = parse_size(size)
            .map_err(|e| eyre!("Invalid disk size '{size}' ({e}); expected e.g. 2G or 512M"))?;
        eyre::ensure!(
            bytes > 0,
            "Invalid disk size '{size}': must be greater than zero"
        );
        if let Some(name) = name {
            validate_extra_disk_name(name)?;
        }
        Ok(Self {
            size: bytes,
            name: name.map(ToOwned::to_owned),
        })
    }
}

/// Check that an `--extra-disk` NAME works as a virtio-blk serial, and as
/// the guest's `/dev/disk/by-id/virtio-NAME`
fn validate_extra_disk_name(name: &str) -> Result<()> {
    eyre::ensure!(
        !name.is_empty(),
        "Invalid extra disk name: must not be empty"
    );
    eyre::ensure!(
        name.len() <= VIRTIO_BLK_ID_BYTES,
        "Invalid extra disk name '{name}': longer than {VIRTIO_BLK_ID_BYTES} bytes, \
         the most a virtio-blk serial holds"
    );
    // A conservative set that udev keeps as is in the by-id name. It must not
    // include EXTRA_DISK_SERIALS_SEPARATOR either.
    eyre::ensure!(
        name.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
        "Invalid extra disk name '{name}': only ASCII letters, digits, '-', '_' and '.' are allowed"
    );
    eyre::ensure!(
        name != IGNITION_SERIAL_NAME,
        "Invalid extra disk name '{name}': reserved for the Ignition config disk"
    );
    Ok(())
}

/// The serials of the `--extra-disk` disks in order: their NAME or `bcvk-extra-N`
///
/// The guest finds each disk at `/dev/disk/by-id/virtio-SERIAL`, so they must
/// be unique.
fn extra_disk_serials(disks: &[ExtraDisk]) -> Result<Vec<String>> {
    let serials: Vec<String> = disks
        .iter()
        .enumerate()
        .map(|(idx, disk)| {
            disk.name
                .clone()
                .unwrap_or_else(|| format!("{EXTRA_DISK_DEFAULT_SERIAL_PREFIX}{idx}"))
        })
        .collect();
    for (idx, serial) in serials.iter().enumerate() {
        if let Some(first) = serials[..idx].iter().position(|s| s == serial) {
            return Err(eyre!(
                "Extra disks {first} and {idx} (counting from 0) would both be named '{serial}'; \
                 names must be unique, and a disk without NAME is named \
                 {EXTRA_DISK_DEFAULT_SERIAL_PREFIX}N"
            ));
        }
    }
    Ok(serials)
}

/// Pool volume name of the VM's `index`th extra disk, next to its `{vm_name}.qcow2`
fn extra_disk_volume_name(vm_name: &str, index: usize) -> String {
    format!("{vm_name}_extra-{index}.qcow2")
}

/// Options for creating and running a bootable container VM
#[derive(Debug, Parser)]
pub struct LibvirtRunOpts {
    /// Container image to run as a bootable VM
    pub image: String,

    /// Name for the VM (auto-generated if not specified)
    #[clap(long)]
    pub name: Option<String>,

    /// Replace existing VM with same name (stop and remove if exists)
    #[clap(long, short = 'R')]
    pub replace: bool,

    #[clap(
        long,
        help = "Instance type (e.g., u1.nano, u1.small, u1.medium). Overrides cpus/memory if specified."
    )]
    pub itype: Option<crate::instancetypes::InstanceType>,

    #[clap(flatten)]
    pub memory: MemoryOpts,

    /// Number of virtual CPUs for the VM (overridden by --itype if specified)
    #[clap(long, default_value = "2")]
    pub cpus: u32,

    /// Disk size for the VM (e.g. 20G, 10240M, or plain number for bytes)
    #[clap(long, default_value = "20G")]
    pub disk_size: String,

    /// Attach a blank disk of SIZE (e.g. 2G) at /dev/disk/by-id/virtio-<name>; repeatable
    ///
    /// NAME, the disk's virtio serial, defaults to bcvk-extra-N for the Nth
    /// disk (from 0). It has at most 20 ASCII letters, digits, '-', '_' or '.'.
    /// The disks are sparse qcow2 images in the libvirt storage pool, removed
    /// with the VM. Use the by-id paths in the guest: its /dev/vdX names
    /// depend on probe order.
    #[clap(long = "extra-disk", value_name = "SIZE[:NAME]", action = clap::ArgAction::Append)]
    pub extra_disks: Vec<ExtraDisk>,

    /// Installation options (filesystem, root-size, etc.)
    #[clap(flatten)]
    pub install: InstallOptions,

    /// Port mapping from host to VM (format: host_port:guest_port, e.g., 8080:80)
    #[clap(long = "port", short = 'p', action = clap::ArgAction::Append)]
    pub port_mappings: Vec<PortMapping>,

    /// Volume mount from host to VM (raw virtiofs tag, for manual mounting)
    #[clap(long = "volume", short = 'v', action = clap::ArgAction::Append)]
    pub raw_volumes: Vec<String>,

    /// Bind mount from host to VM (format: host_path:guest_path)
    #[clap(long = "bind", action = clap::ArgAction::Append)]
    pub bind_mounts: Vec<BindMount>,

    /// Bind mount from host to VM as read-only (format: host_path:guest_path)
    #[clap(long = "bind-ro", action = clap::ArgAction::Append)]
    pub bind_mounts_ro: Vec<BindMount>,

    /// Network mode for the VM
    #[clap(long, default_value = "user")]
    pub network: String,

    /// Keep the VM running in background after creation
    #[clap(long)]
    pub detach: bool,

    /// Automatically SSH into the VM after creation
    #[clap(long)]
    pub ssh: bool,

    /// Wait for SSH to become available and verify connectivity (for testing)
    #[clap(long, conflicts_with = "ssh")]
    pub ssh_wait: bool,

    /// Mount host container storage (RO) at /run/host-container-storage
    #[clap(long = "bind-storage-ro")]
    pub bind_storage_ro: bool,

    /// Implies --bind-storage-ro, but also configure to update from the host
    /// container storage by default.
    #[clap(long, conflicts_with = "target_transport")]
    pub update_from_host: bool,

    /// Firmware type for the VM (defaults to uefi-secure)
    #[clap(long, default_value = "uefi-secure")]
    pub firmware: FirmwareType,

    /// Disable TPM 2.0 support (enabled by default)
    #[clap(long)]
    pub disable_tpm: bool,

    /// Enable firmware debug log (captures OVMF/EDK2 DEBUG output via isa-debugcon)
    #[clap(long)]
    pub firmware_log: bool,

    /// Directory containing secure boot keys (required for uefi-secure)
    #[clap(long)]
    pub secure_boot_keys: Option<Utf8PathBuf>,

    /// User-defined labels for organizing VMs (comma not allowed in labels)
    #[clap(long)]
    pub label: Vec<String>,

    /// Enable graphical console (SPICE) for virt-manager access
    #[clap(long)]
    pub graphical_console: bool,

    /// Create a transient VM that disappears on shutdown/reboot
    #[clap(long)]
    pub transient: bool,

    /// Path to Ignition config file (JSON format) for first-boot provisioning
    #[clap(long = "ignition")]
    pub ignition_config: Option<Utf8PathBuf>,

    /// Path to virtiofsd binary (overrides auto-detection for disk creation)
    #[clap(long = "virtiofsd", env = "VIRTIOFSD_BIN")]
    pub virtiofsd_binary: Option<String>,

    /// Log virtio console (OS/journald on hvc0) to this file (created if absent)
    #[clap(long = "console-log")]
    pub console_log: Option<Utf8PathBuf>,

    /// Log platform console (UEFI/bootloader on ttyS0) to this file (created if absent)
    #[clap(long = "platform-console-log")]
    pub platform_console_log: Option<Utf8PathBuf>,

    /// Additional metadata key-value pairs (used internally, not exposed via CLI)
    #[clap(skip)]
    pub metadata: std::collections::HashMap<String, String>,

    /// Additional SMBIOS credentials to inject (used internally, not exposed via CLI)
    #[clap(skip)]
    pub extra_smbios_credentials: Vec<String>,

    /// Write VM log streams to files in DIR.
    ///
    /// STREAMS is a comma-separated list of: `journal`, `console`
    /// - `journal` → `journal.json` (systemd journal as JSON via virtio-serial channel)
    /// - `console` → `console.txt` (VM virtio console output, i.e. hvc0)
    ///
    /// Examples: `--log-dir=journal,console=/tmp/run-001/`
    ///           `--log-dir=journal=/tmp/logs/`
    #[clap(long, value_name = "STREAMS=DIR")]
    pub log_dir: Option<crate::run_ephemeral::LogDir>,
}

impl LibvirtRunOpts {
    /// Validate that labels don't contain commas
    fn validate_labels(&self) -> Result<()> {
        for label in &self.label {
            if label.contains(',') {
                return Err(eyre::eyre!(
                    "Label '{}' contains comma which is not allowed",
                    label
                ));
            }
        }
        Ok(())
    }

    /// Get resolved memory in MB, using instancetype if specified
    pub fn resolved_memory_mb(&self) -> Result<u32> {
        if let Some(itype) = self.itype {
            Ok(itype.memory_mb())
        } else {
            parse_memory_to_mb(&self.memory.memory)
        }
    }

    /// Get resolved CPU count, using instancetype if specified
    pub fn resolved_cpus(&self) -> Result<u32> {
        if let Some(itype) = self.itype {
            Ok(itype.vcpus())
        } else {
            Ok(self.cpus)
        }
    }
}

/// Wait for SSH to become available on a libvirt domain.
///
/// Uses the same `wait_for_readiness` polling loop as the ephemeral path
/// and `run_ssh_impl`, just with a longer timeout for initial VM boot.
fn wait_for_ssh_ready(
    global_opts: &crate::libvirt::LibvirtOptions,
    domain_name: &str,
    timeout_secs: u64,
) -> Result<()> {
    use std::time::Duration;

    debug!(
        "Waiting for SSH to become available on domain '{}' (timeout: {}s)",
        domain_name, timeout_secs
    );

    // Do expensive setup once: verify domain, extract SSH config, create temp key.
    let ssh_opts = crate::libvirt::ssh::LibvirtSshOpts {
        domain_name: domain_name.to_string(),
        user: "root".to_string(),
        command: vec![],
        strict_host_keys: false,
        timeout: 5,
        log_level: "ERROR".to_string(),
        extra_options: vec![],
        suppress_output: true,
    };
    ssh_opts.verify_domain_running(global_opts)?;
    let ssh_config = ssh_opts.extract_ssh_config(global_opts)?;
    let (temp_key, parsed_extra_options) = ssh_opts.prepare_ssh_session(&ssh_config)?;

    let pb = crate::boot_progress::create_boot_progress_bar();
    let (_elapsed, pb) = crate::utils::wait_for_readiness(
        pb,
        "Waiting for SSH",
        || {
            let mut test_cmd =
                ssh_opts.build_ssh_command(&ssh_config, &temp_key, parsed_extra_options.clone());
            test_cmd.arg("--").arg("true");
            match test_cmd.output() {
                Ok(output) if output.status.success() => Ok(true),
                _ => Ok(false),
            }
        },
        Duration::from_secs(timeout_secs),
        Duration::from_secs(2),
    )?;

    pb.finish_and_clear();
    Ok(())
}

/// Execute the libvirt run command
pub fn run(global_opts: &crate::libvirt::LibvirtOptions, mut opts: LibvirtRunOpts) -> Result<()> {
    use crate::images;

    // Validate labels don't contain commas
    opts.validate_labels()?;

    let extra_disk_serials = extra_disk_serials(&opts.extra_disks)?;

    // Validate --log-dir early (before any expensive work).
    if let Some(ref ld) = opts.log_dir {
        if !ld.path.is_absolute() {
            return Err(color_eyre::eyre::eyre!(
                "--log-dir PATH must be absolute: {:?}",
                ld.path
            ));
        }
    }

    let connect_uri = global_opts.connect.as_deref();
    let lister = match global_opts.connect.as_ref() {
        Some(uri) => DomainLister::with_connection(uri.clone()),
        None => DomainLister::new(),
    };
    let existing_domains = lister
        .list_all_domains()
        .with_context(|| "Failed to list existing domains")?;

    // Generate or validate VM name
    let vm_name = match &opts.name {
        Some(name) => {
            if existing_domains.contains(name) && !opts.replace {
                return Err(color_eyre::eyre::eyre!(
                    "VM '{}' already exists. Use --replace to replace it.",
                    name
                ));
            }
            name.clone()
        }
        None => generate_unique_vm_name(&opts.image, &existing_domains),
    };

    // Before removing or creating anything, check that the VM's own disk
    // images in the pool won't clobber those of another VM
    let pool_path = get_libvirt_storage_pool_path(connect_uri)?;
    let boot_disk_path = (!opts.transient)
        .then(|| pool_path.join(crate::libvirt::base_disks::vm_disk_volume_name(&vm_name)));
    let extra_disk_paths: Vec<Utf8PathBuf> = (0..opts.extra_disks.len())
        .map(|idx| pool_path.join(extra_disk_volume_name(&vm_name, idx)))
        .collect();
    let in_use = disk_images_in_use(&lister, &existing_domains, &vm_name);
    check_new_disk_images(
        boot_disk_path.as_deref(),
        &extra_disk_paths,
        &in_use,
        opts.replace,
        |path| path.try_exists(),
    )?;

    if opts.replace && existing_domains.contains(&vm_name) {
        // Replace mode: remove the existing VM
        println!("Replacing existing VM '{}'...", vm_name);
        crate::libvirt::rm::remove_vm_forced(
            global_opts,
            &vm_name,
            true, // stop if running
        )
        .with_context(|| format!("Failed to remove existing VM '{}'", vm_name))?;
    }

    println!(
        "Creating libvirt domain '{}' (install source container image: {})",
        vm_name, opts.image
    );

    // Get the image digest for caching
    let inspect = images::inspect(&opts.image)?;
    let image_digest = inspect.digest.to_string();
    debug!("Image digest: {}", image_digest);

    // Check Ignition support and validate config file path early
    if let Some(ref ignition_path) = opts.ignition_config {
        let has_ignition = check_ignition_support(&opts.image)?;
        if !has_ignition {
            return Err(eyre!(
                "Image does not support Ignition. See man bcvk-libvirt-run for details."
            ));
        }
        debug!("Image {} supports Ignition", opts.image);

        // Validate that the Ignition config file exists before proceeding
        if !ignition_path.try_exists()? {
            return Err(eyre!("Ignition config file not found: {}", ignition_path));
        }
    }

    if opts.update_from_host {
        opts.bind_storage_ro = true;
        opts.install.target_transport = Some(UPDATE_FROM_HOST_TRANSPORT.to_owned());
    }

    // Add Ignition kernel argument to install options if Ignition config is specified
    // This ensures the kernel arg is baked into the installed system's GRUB configuration
    if opts.ignition_config.is_some() {
        opts.install
            .karg
            .push("ignition.platform.id=qemu".to_string());
        debug!("Added ignition.platform.id=qemu kernel argument to install options");
    }

    // Phase 1: Find or create a base disk image
    let base_disk_path = crate::libvirt::base_disks::find_or_create_base_disk(
        &opts.image,
        &image_digest,
        &opts.install,
        connect_uri,
        opts.virtiofsd_binary.as_deref(),
    )
    .with_context(|| "Failed to find or create base disk")?;

    println!("Using base disk image: {}", base_disk_path);

    // Phase 2: Clone the base disk to create a VM-specific disk (or use base directly if transient)
    let disk_path = if opts.transient {
        println!("Transient mode: using base disk directly with overlay");
        base_disk_path
    } else {
        let cloned_disk =
            crate::libvirt::base_disks::clone_from_base(&base_disk_path, &vm_name, connect_uri)
                .with_context(|| "Failed to clone VM disk from base")?;
        println!("Created VM disk: {}", cloned_disk);
        cloned_disk
    };

    create_extra_disks(
        &extra_disk_paths,
        &opts.extra_disks,
        opts.replace,
        connect_uri,
    )
    .with_context(|| "Failed to create extra disks")?;

    // Phase 3: Create libvirt domain
    println!("Creating libvirt domain...");

    // Define the domain, or create a transient one, which also starts it
    // (simpler than using libvirt/create for files)
    let created = create_libvirt_domain_from_disk(
        &vm_name,
        &disk_path,
        &extra_disk_paths,
        &extra_disk_serials,
        &image_digest,
        &opts,
        global_opts,
    )
    .with_context(|| "Failed to create libvirt domain");
    // Nothing would remove the extra disks if no domain was created. Nor
    // those of a transient one, which leaves nothing behind for `libvirt rm`
    // to find, so remove them from the pool now: the running QEMU keeps them
    // open, and they go away with it.
    let extra_disks_left = if opts.transient || created.is_err() {
        remove_extra_disks(&extra_disk_paths, connect_uri)
    } else {
        Vec::new()
    };
    created?;

    if !opts.transient {
        // A domain that fails to start stays defined with all of its disks,
        // to start again once the problem is fixed, or to remove with
        // `libvirt rm`.
        run_virsh_cmd(
            connect_uri,
            &["start", &vm_name],
            "Failed to start libvirt domain",
        )
        .with_context(|| {
            format!(
                "VM '{vm_name}' was created but failed to start; start it with \
                 `bcvk libvirt start {vm_name}` once fixed, or remove it with \
                 `bcvk libvirt rm {vm_name}`"
            )
        })?;
    }

    // VM is now managed by libvirt, no need to track separately

    let resolved_memory = opts.resolved_memory_mb()?;
    let resolved_cpus = opts.resolved_cpus()?;

    println!("VM '{}' created successfully!", vm_name);
    println!("  Image: {}", opts.image);
    println!("  Disk: {}", disk_path);
    for ((path, disk), serial) in extra_disk_paths
        .iter()
        .zip(&opts.extra_disks)
        .zip(&extra_disk_serials)
    {
        let size = indicatif::BinaryBytes(disk.size);
        if !opts.transient {
            println!("  Extra disk: /dev/disk/by-id/virtio-{serial} ({size}): {path}");
        } else if extra_disks_left.contains(path) {
            println!("  Extra disk: /dev/disk/by-id/virtio-{serial} ({size}): {path}, which could not be removed from the pool");
        } else {
            println!("  Extra disk: /dev/disk/by-id/virtio-{serial} ({size}; removed from the pool, kept until the VM stops)");
        }
    }
    if let Some(ref itype) = opts.itype {
        println!("  Instance Type: {}", itype);
    }
    println!("  Memory: {} MiB", resolved_memory);
    println!("  CPUs: {}", resolved_cpus);

    // Display volume mount information if any
    if !opts.raw_volumes.is_empty() {
        println!("\nRaw volume mounts (manual):");
        for volume_str in opts.raw_volumes.iter() {
            if let Ok((host_path, tag)) = parse_volume_mount(volume_str) {
                println!(
                    "  {} (tag: {}, mount with: mount -t virtiofs {} /your/mount/point)",
                    host_path, tag, tag
                );
            }
        }
    }

    // Display port forwarding information if any
    if !opts.port_mappings.is_empty() {
        println!("\nPort forwarding:");
        for mapping in opts.port_mappings.iter() {
            println!(
                "  localhost:{} -> VM:{}",
                mapping.host_port, mapping.guest_port
            );
        }
    }

    // Display bind mount information
    if !opts.bind_mounts.is_empty() {
        println!("\nBind mounts (read-write):");
        for bind_mount in opts.bind_mounts.iter() {
            println!(
                "  {} → {} (automatically mounted)",
                bind_mount.host_path, bind_mount.guest_path
            );
        }
    }

    if !opts.bind_mounts_ro.is_empty() {
        println!("\nBind mounts (read-only):");
        for bind_mount in opts.bind_mounts_ro.iter() {
            println!(
                "  {} → {} (automatically mounted, read-only)",
                bind_mount.host_path, bind_mount.guest_path
            );
        }
    }

    if opts.ssh_wait {
        // Wait for SSH to be ready and verify connectivity
        wait_for_ssh_ready(global_opts, &vm_name, SSH_WAIT_TIMEOUT_SECONDS)?;
        println!("Ready; use bcvk libvirt ssh to connect");
        Ok(())
    } else if opts.ssh {
        // Wait for SSH then enter interactive shell
        wait_for_ssh_ready(global_opts, &vm_name, SSH_WAIT_TIMEOUT_SECONDS)?;

        // Use the libvirt SSH functionality directly
        let ssh_opts = crate::libvirt::ssh::LibvirtSshOpts {
            domain_name: vm_name,
            user: "root".to_string(),
            command: vec![],
            suppress_output: false,
            strict_host_keys: false,
            timeout: 30,
            log_level: "ERROR".to_string(),
            extra_options: vec![],
        };
        crate::libvirt::ssh::run(global_opts, ssh_opts)
    } else {
        println!("\nUse 'bcvk libvirt ssh {}' to connect", vm_name);
        Ok(())
    }
}

/// Map the disk images of `domains`, other than `vm_name`, to the domain using each
///
/// A domain whose XML can't be read (e.g. a transient one that just went
/// away) is skipped.
fn disk_images_in_use(
    lister: &DomainLister,
    domains: &[String],
    vm_name: &str,
) -> HashMap<Utf8PathBuf, String> {
    let mut in_use = HashMap::new();
    for domain in domains.iter().filter(|d| *d != vm_name) {
        match lister.get_domain_xml(domain) {
            Ok(dom) => {
                for path in crate::domain_list::disk_source_files(&dom) {
                    in_use.insert(Utf8PathBuf::from(path), domain.clone());
                }
            }
            Err(e) => debug!("Not checking the disks of domain '{domain}': {e:#}"),
        }
    }
    in_use
}

/// Check that the VM can create its boot disk image (if not transient) and
/// extra disk images at these paths
///
/// An image another VM uses (`in_use`, see [`disk_images_in_use`]) is an
/// error even with `replace`: VM names are free-form, so another VM's boot
/// disk `{name}.qcow2` can have the name of this VM's extra disk, and the other
/// way around. A leftover extra disk image (e.g. from a VM undefined without
/// `libvirt rm`) is an error unless `replace` is set. A leftover boot disk
/// image has always been replaced.
fn check_new_disk_images(
    boot_disk: Option<&Utf8Path>,
    extra_disks: &[Utf8PathBuf],
    in_use: &HashMap<Utf8PathBuf, String>,
    replace: bool,
    exists: impl Fn(&Utf8Path) -> std::io::Result<bool>,
) -> Result<()> {
    for path in boot_disk
        .into_iter()
        .chain(extra_disks.iter().map(Utf8PathBuf::as_path))
    {
        if let Some(domain) = in_use.get(path) {
            return Err(eyre!(
                "Disk image {path} is in use by VM '{domain}'; choose another --name"
            ));
        }
    }
    if !replace {
        for path in extra_disks {
            if exists(path).with_context(|| format!("Failed to check for disk image {path}"))? {
                let vol_name = path.file_name().unwrap_or(path.as_str());
                return Err(eyre!(
                    "Disk image {path} already exists; remove it \
                     (virsh vol-delete --pool default {vol_name}) or use --replace"
                ));
            }
        }
    }
    Ok(())
}

/// Create the sparse qcow2 images for `--extra-disk` in the default storage pool
///
/// The paths were checked with [`check_new_disk_images`]; with `replace`, an
/// image already there is replaced. If one disk fails, the ones already
/// created are removed.
fn create_extra_disks(
    paths: &[Utf8PathBuf],
    disks: &[ExtraDisk],
    replace: bool,
    connect_uri: Option<&str>,
) -> Result<()> {
    if disks.is_empty() {
        return Ok(());
    }
    // `libvirt rm` deletes disk images as files, so libvirt may still know
    // a volume of the same name and refuse to create it again
    run_virsh_cmd(
        connect_uri,
        &["pool-refresh", "default"],
        "Failed to refresh the default storage pool",
    )?;
    for (idx, (path, disk)) in paths.iter().zip(disks).enumerate() {
        if let Err(e) = create_extra_disk(path, disk.size, replace, connect_uri) {
            remove_extra_disks(&paths[..idx], connect_uri);
            return Err(e);
        }
    }
    Ok(())
}

/// Create one blank qcow2 volume in the default pool, see [`create_extra_disks`]
fn create_extra_disk(
    vol_path: &Utf8Path,
    size: u64,
    replace: bool,
    connect_uri: Option<&str>,
) -> Result<()> {
    let vol_name = vol_path
        .file_name()
        .ok_or_else(|| eyre!("Disk path has no file name: {vol_path}"))?;
    if replace && crate::libvirt::base_disks::remove_volume_if_exists(vol_path, connect_uri)? {
        info!("Deleted existing disk volume: {vol_name}");
    }
    run_virsh_cmd(
        connect_uri,
        &[
            "vol-create-as",
            "default",
            vol_name,
            &size.to_string(),
            "--format",
            "qcow2",
        ],
        &format!("Failed to create extra disk volume '{vol_name}'"),
    )
}

/// Remove extra disk images from the pool, warning about any that can't be
///
/// Returns those that are left.
fn remove_extra_disks(paths: &[Utf8PathBuf], connect_uri: Option<&str>) -> Vec<Utf8PathBuf> {
    let mut left = Vec::new();
    for path in paths {
        match crate::libvirt::base_disks::remove_volume_if_exists(path, connect_uri) {
            Ok(_) => debug!("Removed extra disk image {path}"),
            Err(e) => {
                eprintln!("Warning: Failed to remove extra disk '{path}': {e:#}");
                left.push(path.clone());
            }
        }
    }
    left
}

/// Determine the appropriate default storage pool path based on connection type
fn get_default_pool_path(connect_uri: &str) -> Utf8PathBuf {
    if connect_uri.contains("/session") {
        // User session: use XDG_DATA_HOME or default to ~/.local/share/libvirt/images
        let data_home = std::env::var("XDG_DATA_HOME")
            .ok()
            .map(Utf8PathBuf::from)
            .unwrap_or_else(|| {
                let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
                Utf8PathBuf::from(home).join(".local/share")
            });
        data_home.join("libvirt/images")
    } else {
        // System session: use /var/lib/libvirt/images
        Utf8PathBuf::from("/var/lib/libvirt/images")
    }
}

/// Ensure the default libvirt storage pool exists, creating it if necessary
fn ensure_default_pool(connect_uri: Option<&str>) -> Result<()> {
    // Check if default pool already exists
    let mut cmd = virsh_command(connect_uri)?;
    cmd.args(&["pool-info", "default"]);
    let output = cmd
        .output()
        .with_context(|| "Failed to check for default pool")?;

    if output.status.success() {
        // Pool exists, make sure it's active
        let mut cmd = virsh_command(connect_uri)?;
        cmd.args(&["pool-start", "default"]);
        let _ = cmd.output(); // Ignore errors if already started
        return Ok(());
    }

    // Pool doesn't exist, need to create it
    // Determine the appropriate pool path based on the connection URI
    let pool_path = if let Some(uri) = connect_uri {
        get_default_pool_path(uri)
    } else {
        // If no URI specified, virsh will use its default connection
        // We need to query what that is to determine the appropriate pool path
        let mut cmd = virsh_command(None)?;
        cmd.args(&["uri"]);
        let output = cmd
            .output()
            .with_context(|| "Failed to query default libvirt URI")?;
        let uri_str = String::from_utf8(output.stdout)
            .with_context(|| "Invalid UTF-8 in virsh uri output")?;
        get_default_pool_path(uri_str.trim())
    };
    info!("Creating default storage pool at {:?}", pool_path);

    // Create the directory if it doesn't exist
    fs::create_dir_all(&pool_path)
        .with_context(|| format!("Failed to create pool directory: {:?}", pool_path))?;

    // Create pool XML
    let pool_xml = format!(
        r#"<pool type='dir'>
  <name>default</name>
  <target>
    <path>{}</path>
  </target>
</pool>"#,
        pool_path
    );

    // Write XML to temporary file
    let mut tmpf = tempfile::NamedTempFile::with_prefix("bcvk-libvirt")?;
    tmpf.write_all(pool_xml.as_bytes())
        .with_context(|| "Failed to write pool XML")?;
    let xml_path = tmpf
        .path()
        .to_str()
        .ok_or_else(|| eyre!("Invalid UTF-8 in tempfile"))?;

    // Define the pool
    let mut cmd = virsh_command(connect_uri)?;
    cmd.args(&["pool-define", xml_path]);
    let output = cmd.output().with_context(|| "Failed to define pool")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let _ = std::fs::remove_file(xml_path);

        // Check if the error is because the pool already exists
        if stderr.contains("already exists") {
            // Pool was created by race between our tests
            info!("Default storage pool already exists, continuing");
            return Ok(());
        }

        return Err(color_eyre::eyre::eyre!(
            "Failed to define default pool: {}",
            stderr
        ));
    }

    // Build the pool (creates directory structure)
    let mut cmd = virsh_command(connect_uri)?;
    cmd.args(&["pool-build", "default"]);
    let _ = cmd.output(); // Directory might already exist

    // Start the pool
    let mut cmd = virsh_command(connect_uri)?;
    cmd.args(&["pool-start", "default"]);
    let output = cmd.output().with_context(|| "Failed to start pool")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(color_eyre::eyre::eyre!(
            "Failed to start default pool: {}",
            stderr
        ));
    }

    // Autostart the pool
    let mut cmd = virsh_command(connect_uri)?;
    cmd.args(&["pool-autostart", "default"]);
    let _ = cmd.output(); // Not critical if this fails

    info!("Default storage pool created successfully");
    Ok(())
}

/// Get the path of the default libvirt storage pool
pub fn get_libvirt_storage_pool_path(connect_uri: Option<&str>) -> Result<Utf8PathBuf> {
    // Ensure pool exists before querying
    ensure_default_pool(connect_uri)?;

    let dom = run_virsh_xml(connect_uri, &["pool-dumpxml", "default"])
        .context("Failed to get default storage pool info")?;

    if let Some(path_node) = dom.find("path") {
        let path_str = path_node.text_content().trim();
        if !path_str.is_empty() {
            return Ok(Utf8PathBuf::from(path_str));
        }
    }

    Err(color_eyre::eyre::eyre!(
        "Could not find path in storage pool XML"
    ))
}

/// Generate a unique VM name from an image name
fn generate_unique_vm_name(image: &str, existing_domains: &[String]) -> String {
    // Extract image name from full image path
    let base_name = if let Some(last_slash) = image.rfind('/') {
        &image[last_slash + 1..]
    } else {
        image
    };

    // Remove tag if present
    let base_name = if let Some(colon) = base_name.find(':') {
        &base_name[..colon]
    } else {
        base_name
    };

    // Sanitize name (replace invalid characters with hyphens)
    let sanitized: String = base_name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();

    // Find unique name by appending numbers
    let mut candidate = sanitized.clone();
    let mut counter = 1;

    while existing_domains.contains(&candidate) {
        counter += 1;
        candidate = format!("{}-{}", sanitized, counter);
    }

    candidate
}

/// List all volumes in the default storage pool
pub fn list_storage_pool_volumes(connect_uri: Option<&str>) -> Result<Vec<Utf8PathBuf>> {
    // Get the storage pool path from XML
    let pool_path = get_libvirt_storage_pool_path(connect_uri)?;

    debug!("Scanning storage pool directory: {:?}", pool_path);

    let mut volumes = Vec::new();

    // Read directory and collect volume files
    if let Ok(entries) = fs::read_dir(&pool_path) {
        for entry in entries.flatten() {
            if let Ok(path) = entry.path().into_os_string().into_string() {
                // Filter for disk image files
                if path.ends_with(".raw") || path.ends_with(".qcow2") {
                    volumes.push(Utf8PathBuf::from(path));
                }
            }
        }
    }

    debug!("Found {} volumes in storage pool", volumes.len());
    Ok(volumes)
}

/// Find an available SSH port for port forwarding using random allocation
fn find_available_ssh_port() -> u16 {
    use rand::RngExt;

    // Try random ports in the range 2222-3000 to avoid conflicts in concurrent scenarios
    let mut rng = rand::rng();
    const PORT_RANGE_START: u16 = 2222;
    const PORT_RANGE_END: u16 = 3000;

    // Try up to 100 random attempts
    for _ in 0..100 {
        let port = rng.random_range(PORT_RANGE_START..PORT_RANGE_END);
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }

    // Fallback to sequential search if random allocation fails
    for port in PORT_RANGE_START..PORT_RANGE_END {
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }

    PORT_RANGE_START // Ultimate fallback
}

/// Parse a volume mount string in the format "host_path:tag"
fn parse_volume_mount(volume_str: &str) -> Result<(String, String)> {
    let (host_part, tag_part) = volume_str.split_once(':').ok_or_else(|| {
        color_eyre::eyre::eyre!(
            "Invalid volume format '{}'. Expected format: host_path:tag",
            volume_str
        )
    })?;

    let host_path = host_part.trim();
    let tag = tag_part.trim();

    if host_path.is_empty() || tag.is_empty() {
        return Err(color_eyre::eyre::eyre!(
            "Invalid volume format '{}'. Both host path and tag must be non-empty",
            volume_str
        ));
    }

    // Validate that the host path exists
    let host_path_buf = std::path::Path::new(host_path);
    if !host_path_buf.exists() {
        return Err(color_eyre::eyre::eyre!(
            "Host path '{}' does not exist",
            host_path
        ));
    }

    if !host_path_buf.is_dir() {
        return Err(color_eyre::eyre::eyre!(
            "Host path '{}' is not a directory",
            host_path
        ));
    }

    Ok((host_path.to_string(), tag.to_string()))
}

/// Process bind mounts and add them to the domain builder
///
/// This helper processes a slice of bind mounts, generates virtiofs filesystems,
/// and creates systemd mount unit SMBIOS credentials for automatic mounting.
///
/// Takes ownership of the domain builder and returns it.
fn process_bind_mounts(
    bind_mounts: &[BindMount],
    tag_prefix: &str,
    readonly: bool,
    mut domain_builder: crate::libvirt::domain::DomainBuilder,
    mount_unit_smbios_creds: &mut Vec<String>,
    mount_unit_names: &mut Vec<String>,
) -> Result<crate::libvirt::domain::DomainBuilder> {
    use crate::libvirt::domain::VirtiofsFilesystem;

    if bind_mounts.is_empty() {
        return Ok(domain_builder);
    }

    let mount_type = if readonly { "read-only" } else { "read-write" };
    debug!(
        "Processing {} {} bind mount(s)",
        bind_mounts.len(),
        mount_type
    );

    for (idx, bind_mount) in bind_mounts.iter().enumerate() {
        bind_mount
            .validate()
            .with_context(|| format!("Failed to validate bind mount '{bind_mount:?}'"))?;

        // Generate unique virtiofs tag for this bind mount
        let tag = format!("{}{}", tag_prefix, idx);

        let access_desc = if readonly { "read-only " } else { "" };
        debug!(
            "Adding {}bind mount: {} (host) → {} (guest) with tag '{}'",
            access_desc, bind_mount.host_path, bind_mount.guest_path, tag
        );

        let virtiofs_fs = VirtiofsFilesystem {
            source_dir: bind_mount.host_path.clone(),
            tag: tag.clone(),
            readonly,
        };

        domain_builder = domain_builder.with_virtiofs_filesystem(virtiofs_fs);

        // Generate SMBIOS credential for mount unit (without dropin)
        let unit_name = crate::credentials::guest_path_to_unit_name(&bind_mount.guest_path);
        let mount_unit_content = crate::credentials::generate_virtiofs_mount_unit(
            &tag,
            &bind_mount.guest_path,
            readonly,
        );
        let encoded_mount = data_encoding::BASE64.encode(mount_unit_content.as_bytes());
        let mount_cred =
            format!("io.systemd.credential.binary:systemd.extra-unit.{unit_name}={encoded_mount}");
        mount_unit_smbios_creds.push(mount_cred);
        mount_unit_names.push(unit_name);
    }

    Ok(domain_builder)
}

/// Check if the libvirt version supports readonly virtiofs filesystems
/// Requires libvirt 11.0+ and modern QEMU with rust-based virtiofsd
fn check_libvirt_readonly_support() -> Result<()> {
    let version = crate::libvirt::status::parse_libvirt_version()
        .with_context(|| "Failed to check libvirt version")?;

    if crate::libvirt::status::supports_readonly_virtiofs(&version) {
        Ok(())
    } else {
        match version {
            Some(v) => Err(color_eyre::eyre::eyre!(
                "The --bind-storage-ro flag requires libvirt 11.0 or later for readonly virtiofs support. \
                Current version: {}",
                v.full_version
            )),
            None => Err(color_eyre::eyre::eyre!(
                "Could not parse libvirt version. \
                The --bind-storage-ro flag requires libvirt 11.0+ with rust-based virtiofsd support. \
                Please ensure you have a compatible libvirt version installed."
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn test_parse_volume_mount_valid() {
        let result = parse_volume_mount("/tmp:mytag");
        assert!(result.is_ok());
        let (host, tag) = result.unwrap();
        assert_eq!(host, "/tmp");
        assert_eq!(tag, "mytag");
    }

    #[test]
    fn test_parse_volume_mount_invalid_format() {
        let result = parse_volume_mount("/tmp");
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Expected format: host_path:tag"));
    }

    #[test]
    fn test_parse_volume_mount_empty_parts() {
        let result = parse_volume_mount(":mytag");
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Both host path and tag must be non-empty"));
    }

    #[test]
    fn test_parse_volume_mount_nonexistent_host() {
        let result = parse_volume_mount("/nonexistent/path/that/does/not/exist:mytag");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("does not exist"));
    }

    #[test]
    fn test_parse_extra_disk() {
        let cases: &[(&str, Result<(u64, Option<&str>), &str>)] = &[
            ("2G", Ok((2 * GIB, None))),
            ("512M", Ok((512 * 1024 * 1024, None))),
            ("1073741824", Ok((GIB, None))),
            ("2G:var", Ok((2 * GIB, Some("var")))),
            ("1G:my-disk_1.0", Ok((GIB, Some("my-disk_1.0")))),
            (
                "1G:abcdefghij0123456789",
                Ok((GIB, Some("abcdefghij0123456789"))),
            ),
            ("0", Err("must be greater than zero")),
            ("0G:var", Err("must be greater than zero")),
            ("", Err("Invalid disk size ''")),
            (":var", Err("Invalid disk size ''")),
            ("2X", Err("Invalid disk size '2X'")),
            ("-1G", Err("expected e.g. 2G or 512M")),
            ("16777216T", Err("Size too large")),
            ("2G:", Err("Invalid extra disk name: must not be empty")),
            ("2G:abcdefghij0123456789x", Err("longer than 20 bytes")),
            ("2G:a b", Err("only ASCII letters, digits")),
            ("2G:a,b", Err("only ASCII letters, digits")),
            ("2G:a/b", Err("only ASCII letters, digits")),
            ("2G:var:x", Err("only ASCII letters, digits")),
            ("2G:d\u{e9}j\u{e0}", Err("only ASCII letters, digits")),
            ("2G:ignition", Err("reserved for the Ignition config disk")),
        ];
        for (input, expected) in cases {
            match (input.parse::<ExtraDisk>(), expected) {
                (Ok(disk), Ok((bytes, name))) => {
                    assert_eq!(disk.size, *bytes, "input {input:?}");
                    assert_eq!(disk.name.as_deref(), *name, "input {input:?}");
                }
                (Err(e), Err(msg)) => {
                    let e = e.to_string();
                    assert!(e.contains(msg), "input {input:?}: {e:?} lacks {msg:?}");
                }
                (got, _) => panic!("input {input:?}: expected {expected:?}, got {got:?}"),
            }
        }
    }

    #[test]
    fn test_extra_disk_serials() {
        let cases: &[(&[&str], Result<&[&str], &str>)] = &[
            (&[], Ok(&[])),
            (&["2G", "1G"], Ok(&["bcvk-extra-0", "bcvk-extra-1"])),
            (&["2G:var", "1G"], Ok(&["var", "bcvk-extra-1"])),
            (&["2G", "1G:boot"], Ok(&["bcvk-extra-0", "boot"])),
            // A disk may be given its own default name
            (
                &["2G:bcvk-extra-0", "1G"],
                Ok(&["bcvk-extra-0", "bcvk-extra-1"]),
            ),
            (
                &["2G:var", "1G:var"],
                Err("Extra disks 0 and 1 (counting from 0) would both be named 'var'"),
            ),
            (
                &["2G", "1G", "1G:bcvk-extra-0"],
                Err("Extra disks 0 and 2 (counting from 0) would both be named 'bcvk-extra-0'"),
            ),
            (
                &["2G:bcvk-extra-1", "1G"],
                Err("Extra disks 0 and 1 (counting from 0) would both be named 'bcvk-extra-1'"),
            ),
        ];
        for (args, expected) in cases {
            let disks: Vec<ExtraDisk> = args.iter().map(|a| a.parse().unwrap()).collect();
            match (extra_disk_serials(&disks), expected) {
                (Ok(serials), Ok(want)) => assert_eq!(serials, *want, "args {args:?}"),
                (Err(e), Err(msg)) => {
                    let e = e.to_string();
                    assert!(e.contains(msg), "args {args:?}: {e:?} lacks {msg:?}");
                }
                (got, _) => panic!("args {args:?}: expected {expected:?}, got {got:?}"),
            }
        }
    }

    #[test]
    fn test_extra_disk_cli() {
        let parse = |args: &[&str]| {
            LibvirtRunOpts::try_parse_from(
                ["run"].iter().chain(args).chain(&["quay.io/example/image"]),
            )
            .map(|opts| opts.extra_disks)
        };
        assert!(parse(&[]).unwrap().is_empty());
        assert_eq!(
            parse(&["--extra-disk", "2G:var", "--extra-disk=1G"]).unwrap(),
            [
                ExtraDisk {
                    size: 2 * GIB,
                    name: Some("var".into())
                },
                ExtraDisk {
                    size: GIB,
                    name: None
                }
            ]
        );
        for (arg, msg) in [
            ("lots", "Invalid disk size 'lots'"),
            ("1G:no/slash", "Invalid extra disk name 'no/slash'"),
        ] {
            let err = parse(&["--extra-disk", arg]).unwrap_err().to_string();
            assert!(err.contains(msg), "{err}");
        }
    }

    #[test]
    fn test_check_new_disk_images() {
        let in_use: HashMap<Utf8PathBuf, String> = [
            ("/pool/other.qcow2", "other"),
            ("/pool/other_extra-0.qcow2", "other"),
            ("/pool/foo_extra-0.qcow2", "foo_extra-0"),
        ]
        .into_iter()
        .map(|(path, domain)| (path.into(), domain.into()))
        .collect();
        let existing = ["/pool/left_extra-0.qcow2", "/pool/left.qcow2"];
        // (boot disk, extra disks, replace) -> error containing, if any
        let cases: &[(Option<&str>, &[&str], bool, Option<&str>)] = &[
            (Some("/pool/new.qcow2"), &[], false, None),
            (
                Some("/pool/new.qcow2"),
                &["/pool/new_extra-0.qcow2", "/pool/new_extra-1.qcow2"],
                false,
                None,
            ),
            (None, &["/pool/new_extra-0.qcow2"], false, None),
            // A leftover boot disk image is replaced as it always was
            (Some("/pool/left.qcow2"), &[], false, None),
            // A leftover extra disk image only with --replace
            (
                Some("/pool/left.qcow2"),
                &["/pool/left_extra-0.qcow2"],
                false,
                Some("Disk image /pool/left_extra-0.qcow2 already exists"),
            ),
            (
                Some("/pool/left.qcow2"),
                &["/pool/left_extra-0.qcow2"],
                true,
                None,
            ),
            // Another VM's disks, never
            (
                Some("/pool/foo.qcow2"),
                &["/pool/foo_extra-0.qcow2"],
                true,
                Some("/pool/foo_extra-0.qcow2 is in use by VM 'foo_extra-0'"),
            ),
            (
                Some("/pool/other_extra-0.qcow2"),
                &[],
                true,
                Some("/pool/other_extra-0.qcow2 is in use by VM 'other'"),
            ),
            (
                None,
                &["/pool/other.qcow2"],
                false,
                Some("/pool/other.qcow2 is in use by VM 'other'"),
            ),
        ];
        for (boot_disk, extra_disks, replace, expected) in cases {
            let extra_disks: Vec<Utf8PathBuf> = extra_disks.iter().map(Into::into).collect();
            let result = check_new_disk_images(
                boot_disk.map(Utf8Path::new),
                &extra_disks,
                &in_use,
                *replace,
                |path| Ok(existing.contains(&path.as_str())),
            );
            let case = format!("{boot_disk:?} {extra_disks:?} replace={replace}");
            match (result, expected) {
                (Ok(()), None) => {}
                (Err(e), Some(msg)) => {
                    let e = e.to_string();
                    assert!(e.contains(msg), "{case}: {e:?} lacks {msg:?}");
                }
                (got, _) => panic!("{case}: expected {expected:?}, got {got:?}"),
            }
        }
    }

    #[test]
    fn test_extra_disk_volume_name() {
        assert_eq!(extra_disk_volume_name("myvm", 0), "myvm_extra-0.qcow2");
        assert_eq!(extra_disk_volume_name("myvm", 11), "myvm_extra-11.qcow2");
    }

    #[test]
    fn test_parse_port_mapping_valid() {
        let result = "8080:80".parse::<PortMapping>();
        assert!(result.is_ok());
        let mapping = result.unwrap();
        assert_eq!(mapping.host_port, 8080);
        assert_eq!(mapping.guest_port, 80);
    }

    #[test]
    fn test_parse_port_mapping_same_port() {
        let result = "80:80".parse::<PortMapping>();
        assert!(result.is_ok());
        let mapping = result.unwrap();
        assert_eq!(mapping.host_port, 80);
        assert_eq!(mapping.guest_port, 80);
    }

    #[test]
    fn test_parse_port_mapping_invalid_format() {
        let result = "8080".parse::<PortMapping>();
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Expected format: host_port:guest_port"));
    }

    #[test]
    fn test_parse_port_mapping_invalid_host_port() {
        let result = "abc:80".parse::<PortMapping>();
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Invalid host port"));
    }

    #[test]
    fn test_parse_port_mapping_invalid_guest_port() {
        let result = "8080:xyz".parse::<PortMapping>();
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Invalid guest port"));
    }

    #[test]
    fn test_parse_port_mapping_port_out_of_range() {
        let result = "70000:80".parse::<PortMapping>();
        assert!(result.is_err());
    }
}

/// Check if the container image has Ignition support
///
/// Checks for labels indicating Ignition support:
/// - 'coreos.ignition' (future convention, not yet widely used)
/// - 'com.coreos.osname' (heuristic: CoreOS-based images likely have Ignition)
///
/// Returns true if the image is likely to support Ignition.
fn check_ignition_support(image: &str) -> Result<bool> {
    use std::collections::HashMap;
    use std::process::Stdio;

    // Fetch all labels with a single podman inspect call
    let output = std::process::Command::new("podman")
        .args(["image", "inspect", "--format", "{{json .Labels}}", image])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("Failed to inspect image for labels")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(eyre!(
            "Failed to inspect image {} for labels: {}",
            image,
            stderr.trim()
        ));
    }

    // Parse the JSON output
    let labels: HashMap<String, String> =
        serde_json::from_slice(&output.stdout).context("Failed to parse image labels as JSON")?;

    // Check for coreos.ignition label (could contain version info or just "1")
    if let Some(ignition_value) = labels.get("coreos.ignition") {
        if !ignition_value.is_empty() {
            debug!(
                "Image {} has coreos.ignition={} label",
                image, ignition_value
            );
            return Ok(true);
        }
    }

    // Fallback: check for com.coreos.osname (CoreOS-based images)
    if let Some(osname_value) = labels.get("com.coreos.osname").filter(|v| !v.is_empty()) {
        debug!(
            "Image {} has com.coreos.osname={}, assuming Ignition support",
            image, osname_value
        );
        return Ok(true);
    }

    debug!("Image {} does not appear to support Ignition", image);
    Ok(false)
}

/// Create a libvirt domain directly from a disk image file
///
/// A persistent domain is only defined, not started; a transient one is
/// created and started.
fn create_libvirt_domain_from_disk(
    domain_name: &str,
    disk_path: &Utf8Path,
    extra_disk_paths: &[Utf8PathBuf],
    extra_disk_serials: &[String],
    image_digest: &str,
    opts: &LibvirtRunOpts,
    global_opts: &crate::libvirt::LibvirtOptions,
) -> Result<()> {
    use crate::libvirt::domain::DomainBuilder;
    use crate::ssh::generate_ssh_keypair;

    // Generate SSH keypair for the domain
    debug!(
        "Generating ephemeral SSH keypair for domain '{}'",
        domain_name
    );

    // Find available SSH port for this domain
    let ssh_port = find_available_ssh_port();
    debug!(
        "Allocated SSH port {} for domain '{}'",
        ssh_port, domain_name
    );

    // Use temporary files for key generation, then read content and clean up
    let temp_dir = tempfile::tempdir()
        .map_err(|e| color_eyre::eyre::eyre!("Failed to create temporary directory: {}", e))?;

    // Generate keypair
    let keypair = generate_ssh_keypair(
        camino::Utf8Path::from_path(temp_dir.path()).unwrap(),
        "id_rsa",
    )?;

    // Read the key contents from the generated keypair
    let private_key_content = std::fs::read_to_string(&keypair.private_key_path)
        .map_err(|e| color_eyre::eyre::eyre!("Failed to read generated private key: {}", e))?;
    let public_key_content = std::fs::read_to_string(&keypair.public_key_path)
        .map_err(|e| color_eyre::eyre::eyre!("Failed to read generated public key: {}", e))?;

    let private_key_base64 = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        private_key_content.as_bytes(),
    );
    debug!("Generated ephemeral SSH keypair (will be stored in domain XML)");

    // Generate SMBIOS credential for SSH key injection and systemd environment configuration
    // Combine SSH key setup and storage opts for systemd contexts
    let mut tmpfiles_content = crate::credentials::key_to_root_tmpfiles_d(&public_key_content);

    let memory = opts.resolved_memory_mb()?;
    let cpus = opts.resolved_cpus()?;

    // Setup secure boot if requested
    let secure_boot_config = if let Some(keys) = opts.secure_boot_keys.as_deref() {
        use crate::libvirt::secureboot;

        eyre::ensure!(opts.firmware == FirmwareType::UefiSecure);

        // The VARS file is the domain's NVRAM, so `virsh undefine --nvram` removes it
        let pool_path = get_libvirt_storage_pool_path(global_opts.connect.as_deref())
            .context("Failed to get libvirt storage pool path for secure boot vars")?;
        let vars_output_path = pool_path.join(secureboot::vars_filename(domain_name));

        info!("Setting up secure boot configuration from {}", keys);
        let config = secureboot::setup_secure_boot(&keys, &vars_output_path)
            .context("Failed to setup secure boot")?;
        Some(config)
    } else {
        None
    };

    // Build domain XML using the existing DomainBuilder with bootc metadata and SSH keys
    let mut domain_builder = DomainBuilder::new()
        .with_name(domain_name)
        .with_memory(memory.into())
        .with_vcpus(cpus)
        .with_disk(disk_path.as_str())
        .with_transient_disk(opts.transient)
        .with_network("none") // Use QEMU args for SSH networking instead
        .with_firmware(opts.firmware)
        .with_tpm(!opts.disable_tpm);
    for (path, serial) in extra_disk_paths.iter().zip(extra_disk_serials) {
        domain_builder = domain_builder.with_extra_disk(path.as_str(), serial);
    }
    if opts.firmware_log {
        domain_builder =
            domain_builder.with_firmware_log(crate::libvirt::domain::FirmwareLogOutput::Console);
    }
    if opts.graphical_console {
        domain_builder = domain_builder.with_graphical_console();
    }
    domain_builder = domain_builder
        .with_metadata("bootc:source-image", &opts.image)
        .with_metadata("bootc:memory-mb", &memory.to_string())
        .with_metadata("bootc:vcpus", &cpus.to_string())
        .with_metadata("bootc:disk-size-gb", &opts.disk_size.to_string())
        .with_metadata(
            "bootc:filesystem",
            opts.install
                .filesystem
                .as_ref()
                .unwrap_or(&"ext4".to_string()),
        )
        .with_metadata("bootc:network", &opts.network)
        .with_metadata("bootc:ssh-generated", "true")
        .with_metadata("bootc:ssh-private-key-base64", &private_key_base64)
        .with_metadata("bootc:ssh-port", &ssh_port.to_string())
        .with_metadata("bootc:image-digest", image_digest);

    // Add instance type metadata if specified
    if let Some(itype) = opts.itype {
        domain_builder = domain_builder.with_metadata("bootc:instance-type", &itype.to_string());
    }

    // Add labels if specified
    if !opts.label.is_empty() {
        let labels = opts.label.join(",");
        domain_builder = domain_builder.with_metadata("bootc:label", &labels);
    }

    // Add any additional metadata from caller
    for (key, value) in &opts.metadata {
        domain_builder = domain_builder.with_metadata(key, value);
    }

    // Add secure boot configuration if enabled
    if let Some(ref sb_config) = secure_boot_config {
        // Get firmware info with paths and formats from QEMU firmware descriptors
        let firmware_info = crate::libvirt::secureboot::find_secure_boot_firmware()
            .context("Failed to find secure boot firmware")?;
        let sb_vars_path = sb_config
            .vars_path
            .canonicalize_utf8()
            .context("Canonicalizing secureboot vars path")?;

        // Use the formats from the firmware descriptors
        domain_builder = domain_builder
            .with_ovmf_code_path(firmware_info.code_path.as_str(), &firmware_info.code_format)
            .with_nvram(sb_vars_path.as_str(), &sb_config.vars_format);

        // Add secure boot keys path to metadata for reference
        domain_builder =
            domain_builder.with_metadata("bootc:secure-boot-keys", sb_config.key_dir.as_str());
    }

    // Add user-specified raw volume mounts (manual virtiofs tags)
    if !opts.raw_volumes.is_empty() {
        debug!("Processing {} raw volume mount(s)", opts.raw_volumes.len());

        for volume_str in opts.raw_volumes.iter() {
            let (host_path, tag) = parse_volume_mount(volume_str)
                .with_context(|| format!("Failed to parse volume mount '{}'", volume_str))?;

            debug!(
                "Adding raw volume mount: {} (host) with tag '{}'",
                host_path, tag
            );

            let virtiofs_fs = VirtiofsFilesystem {
                source_dir: host_path.clone(),
                tag: tag.clone(),
                readonly: false,
            };

            domain_builder = domain_builder.with_virtiofs_filesystem(virtiofs_fs);
        }
    }

    // Collect SMBIOS credentials and mount unit names
    let mut smbios_creds = Vec::new();
    let mut mount_unit_names = Vec::new();

    // Process bind mounts (read-write and read-only)
    domain_builder = process_bind_mounts(
        &opts.bind_mounts,
        "bcvk-bind-",
        false,
        domain_builder,
        &mut smbios_creds,
        &mut mount_unit_names,
    )?;

    domain_builder = process_bind_mounts(
        &opts.bind_mounts_ro,
        "bcvk-bind-ro-",
        true,
        domain_builder,
        &mut smbios_creds,
        &mut mount_unit_names,
    )?;

    // Add container storage mount if requested
    if opts.bind_storage_ro {
        // Check libvirt version compatibility for readonly virtiofs
        check_libvirt_readonly_support().context("libvirt version compatibility check failed")?;

        let storage_path = crate::utils::detect_container_storage_path()
            .context("Failed to detect container storage path.")?;
        crate::utils::validate_container_storage_path(&storage_path)
            .context("Container storage validation failed")?;

        debug!(
            "Adding container storage from {} as hoststorage virtiofs mount",
            storage_path
        );

        let virtiofs_fs = VirtiofsFilesystem {
            source_dir: storage_path.to_string(),
            tag: "hoststorage".to_string(),
            readonly: true,
        };

        domain_builder = domain_builder
            .with_virtiofs_filesystem(virtiofs_fs)
            .with_metadata("bootc:bind-storage-ro", "true")
            .with_metadata("bootc:storage-path", storage_path.as_str());

        // Generate mount unit for automatic mounting at /run/host-container-storage
        let guest_mount_path = "/run/host-container-storage";
        let unit_name = crate::credentials::guest_path_to_unit_name(guest_mount_path);
        let mount_unit_content =
            crate::credentials::generate_virtiofs_mount_unit("hoststorage", guest_mount_path, true);
        let encoded_mount = data_encoding::BASE64.encode(mount_unit_content.as_bytes());
        let mount_cred =
            format!("io.systemd.credential.binary:systemd.extra-unit.{unit_name}={encoded_mount}");
        smbios_creds.push(mount_cred);
        mount_unit_names.push(unit_name);

        // Add tmpfiles.d lines and systemd service credentials for STORAGE_OPTS
        tmpfiles_content.push_str(&crate::credentials::storage_opts_tmpfiles_d_lines());
        smbios_creds.extend(
            crate::credentials::smbios_creds_for_storage_opts()
                .context("Failed to generate storage opts credentials")?,
        );
    }

    // Handle Ignition config injection if specified
    if let Some(ref ignition_path) = opts.ignition_config {
        debug!("Processing Ignition config from {}", ignition_path);

        // Copy Ignition config to libvirt pool for persistence
        // (file existence already validated earlier in run())
        let pool_path = get_libvirt_storage_pool_path(global_opts.connect.as_deref())
            .context("Failed to get libvirt storage pool path for Ignition config")?;
        let ignition_persistent_path = pool_path.join(format!("{}_ignition.json", domain_name));

        std::fs::copy(ignition_path, &ignition_persistent_path).with_context(|| {
            format!(
                "Failed to copy Ignition config to {}",
                ignition_persistent_path
            )
        })?;
        debug!("Copied Ignition config to {}", ignition_persistent_path);

        // Configure Ignition injection based on architecture
        let arch = std::env::consts::ARCH;
        match arch {
            "x86_64" | "aarch64" => {
                // Use fw_cfg for x86_64/aarch64 (standard QEMU platforms)
                debug!("Adding Ignition config via fw_cfg for {}", arch);
                const IGNITION_FW_CFG_NAME: &str = "opt/com.coreos/config";
                domain_builder = domain_builder.add_fw_cfg(
                    IGNITION_FW_CFG_NAME.to_string(),
                    ignition_persistent_path.to_string(),
                );
            }
            "s390x" | "powerpc64le" => {
                // Use virtio-blk with serial="ignition" for s390x/ppc64le
                debug!("Adding Ignition config via virtio-blk for {}", arch);
                domain_builder =
                    domain_builder.with_ignition_disk(ignition_persistent_path.to_string());
            }
            _ => {
                return Err(eyre!(
                    "Ignition config injection not supported on architecture: {}\n\
                     Supported architectures: x86_64, aarch64, s390x, powerpc64le",
                    arch
                ));
            }
        }

        // Add metadata about Ignition
        domain_builder = domain_builder
            .with_metadata("bootc:ignition-config", ignition_path.as_str())
            .with_metadata(
                "bootc:ignition-persistent-path",
                ignition_persistent_path.as_str(),
            );
    }

    // Create a dropin for remote-fs.target that wants all virtiofs mount units.
    // We use remote-fs.target because virtiofs is conceptually similar to a remote
    // filesystem - it requires virtio transport infrastructure, like NFS needs network.
    if !mount_unit_names.is_empty() {
        let wants_list = mount_unit_names.join(" ");
        let dropin_content = format!("[Unit]\nWants={}\n", wants_list);
        let encoded_dropin = data_encoding::BASE64.encode(dropin_content.as_bytes());
        let dropin_cred = format!(
            "io.systemd.credential.binary:systemd.unit-dropin.remote-fs.target~bcvk-mounts={encoded_dropin}"
        );
        smbios_creds.push(dropin_cred);
    }

    // Validate and record the journal log file path if requested via --log-dir.
    // For libvirt we only support target=file:, not stdout (there is no persistent
    // bcvk process to relay the stream; QEMU writes directly to the file via chardev).
    // Journal output is always JSON when writing to a file (libvirt only supports file).
    let journal_file_path: Option<std::path::PathBuf> = if let Some(path) =
        opts.log_dir.as_ref().and_then(|d| d.journal_path())
    {
        // Validate parent directory exists before handing off to libvirt.
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                return Err(color_eyre::eyre::eyre!(
                    "--log-dir journal parent directory does not exist: {parent:?}"
                ));
            }
        }
        // Inject SMBIOS credentials for both streaming units (real-root + initrd).
        let encoded_unit =
            data_encoding::BASE64.encode(crate::run_ephemeral::JOURNAL_STREAM_UNIT.as_bytes());
        smbios_creds.push(format!(
            "io.systemd.credential.binary:systemd.extra-unit.bcvk-journal-stream.service={encoded_unit}"
        ));
        let encoded_unit_initrd = data_encoding::BASE64
            .encode(crate::run_ephemeral::JOURNAL_STREAM_INITRD_UNIT.as_bytes());
        smbios_creds.push(format!(
            "io.systemd.credential.binary:systemd.extra-unit.bcvk-journal-stream-initrd.service={encoded_unit_initrd}"
        ));
        let journal_dropin =
            "[Unit]\nWants=bcvk-journal-stream.service bcvk-journal-stream-initrd.service\n";
        let encoded_dropin = data_encoding::BASE64.encode(journal_dropin.as_bytes());
        smbios_creds.push(format!(
            "io.systemd.credential.binary:systemd.unit-dropin.sysinit.target~bcvk-journal={encoded_dropin}"
        ));
        debug!("Injected journal streaming unit credentials (file={path:?})");
        Some(path)
    } else {
        None
    };

    let mut qemu_args = Vec::new();

    // Build QEMU args with all SMBIOS credentials
    {
        let encoded = data_encoding::BASE64.encode(tmpfiles_content.as_bytes());
        let smbios_cred = format!("io.systemd.credential.binary:tmpfiles.extra={encoded}");
        qemu_args.extend([
            "-smbios".to_string(),
            format!("type=11,value={}", smbios_cred),
        ]);
    }

    // Add all SMBIOS credentials (mount units, storage opts, etc.)
    for cred in smbios_creds {
        qemu_args.push("-smbios".to_string());
        qemu_args.push(format!("type=11,value={}", cred));
    }

    // Add extra SMBIOS credentials from opts
    for extra_cred in &opts.extra_smbios_credentials {
        qemu_args.push("-smbios".to_string());
        qemu_args.push(format!("type=11,value={}", extra_cred));
    }

    // If journal output was requested, configure the DomainBuilder to emit a
    // <channel type='file'> element.  Libvirt attaches it to the existing
    // virtio-serial controller (created implicitly for the virtio console), so
    // no extra QEMU args are needed.
    if let Some(ref jpath) = journal_file_path {
        let path_str = jpath
            .to_str()
            .ok_or_else(|| color_eyre::eyre::eyre!("journal file path is not valid UTF-8"))?;
        domain_builder = domain_builder.with_journal_channel_file(path_str);
        debug!("Added journal channel file → {path_str}");

        // Also wire up the initrd journal channel (journal-initrd.json).
        let initrd_path = opts
            .log_dir
            .as_ref()
            .and_then(|d| d.journal_initrd_path())
            .expect("journal_initrd_path always Some when journal_path is Some");
        let initrd_path_str = initrd_path
            .to_str()
            .ok_or_else(|| color_eyre::eyre::eyre!("journal-initrd path is not valid UTF-8"))?;
        domain_builder = domain_builder.with_journal_initrd_channel_file(initrd_path_str);
        debug!("Added journal-initrd channel file → {initrd_path_str}");
    }

    // Build netdev user mode networking with port forwarding
    let mut hostfwd_args = vec![format!("tcp::{}-:22", ssh_port)];

    // Add user-specified port mappings
    for mapping in opts.port_mappings.iter() {
        hostfwd_args.push(format!(
            "tcp::{}-:{}",
            mapping.host_port, mapping.guest_port
        ));
    }

    let netdev_config = format!(
        "user,id=ssh0,{}",
        hostfwd_args
            .iter()
            .map(|fwd| format!("hostfwd={}", fwd))
            .collect::<Vec<_>>()
            .join(",")
    );

    qemu_args.push("-netdev".to_string());
    qemu_args.push(netdev_config);
    qemu_args.push("-device".to_string());
    qemu_args.push("virtio-net-pci,netdev=ssh0,addr=0x3".to_string());

    // Helper closure: resolve to absolute path, guard against directory, pre-create.
    // QEMU's chardev logfile= requires the file to exist before the domain starts.
    let resolve_log_path = |log_path: &Utf8Path, flag: &str| -> Result<Utf8PathBuf> {
        let raw_parent = log_path.parent().unwrap_or(Utf8Path::new("."));
        let effective_parent = if raw_parent.as_str().is_empty() {
            Utf8Path::new(".")
        } else {
            raw_parent
        };
        let parent = effective_parent
            .canonicalize_utf8()
            .with_context(|| format!("{flag} parent directory not found: {log_path}"))?;
        let abs = parent.join(log_path.file_name().unwrap_or(log_path.as_str()));
        if abs.is_dir() {
            eyre::bail!("{flag} path is a directory: {abs}");
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&abs)
            .with_context(|| format!("create {flag} log file {abs}"))?;
        Ok(abs)
    };

    // --log-dir=console=DIR takes precedence over the legacy --console-log flag if
    // both are somehow set; in practice only one will be provided.
    let virtio_log_path: Option<Utf8PathBuf> = opts
        .log_dir
        .as_ref()
        .and_then(|d| d.console_path())
        .map(|p| {
            Utf8PathBuf::try_from(p).map_err(|e| eyre!("console log path is not valid UTF-8: {e}"))
        })
        .transpose()?
        .or_else(|| opts.console_log.clone());

    let virtio_log = virtio_log_path
        .as_deref()
        .map(|p| resolve_log_path(p, "--log-dir/--console-log"))
        .transpose()?;

    let serial_log = opts
        .platform_console_log
        .as_deref()
        .map(|p| resolve_log_path(p, "--platform-console-log"))
        .transpose()?;

    if let (Some(v), Some(s)) = (&virtio_log, &serial_log) {
        if v == s {
            eyre::bail!(
                "--console-log and --platform-console-log cannot point to the same file \
                 (QEMU opens each chardev logfile independently and returns EBUSY if both \
                 paths are identical)"
            );
        }
    }

    if let Some(p) = &virtio_log {
        domain_builder = domain_builder.with_virtio_console_log(p.as_str());
    }
    if let Some(p) = &serial_log {
        domain_builder = domain_builder.with_serial_console_log(p.as_str());
    }

    let domain_xml = domain_builder
        .with_qemu_args(qemu_args)
        .build_xml()
        .with_context(|| "Failed to build domain XML")?;

    // Write XML to temporary file
    let mut tmp_domain_file = tempfile::NamedTempFile::with_prefix("bcvk-libvirt")?;
    tmp_domain_file
        .as_file_mut()
        .write_all(domain_xml.as_bytes())
        .with_context(|| "Failed to write domain XML")?;
    let xml_path = tmp_domain_file
        .path()
        .to_str()
        .ok_or_else(|| eyre!("Invalid UTF-8 in tempfile"))?;

    let connect_uri = global_opts.connect.as_deref();

    // Create domain (transient or persistent)
    if opts.transient {
        // Create transient domain (single command - domain disappears on shutdown)
        run_virsh_cmd(
            connect_uri,
            &["create", &xml_path],
            "Failed to create transient libvirt domain",
        )?;
    } else {
        // Define the domain (persistent); the caller starts it
        run_virsh_cmd(
            connect_uri,
            &["define", &xml_path],
            "Failed to define libvirt domain",
        )?;
    }

    Ok(())
}
