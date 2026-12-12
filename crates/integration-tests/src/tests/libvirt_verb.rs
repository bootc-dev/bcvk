//! Integration tests for the libvirt verb with domain management subcommands
//!
//! These tests verify the libvirt command structure:
//! - `bcvk libvirt run` - Run bootable containers as persistent VMs
//! - `bcvk libvirt list` - List bootc domains
//! - `bcvk libvirt list-volumes` - List available bootc volumes
//! - `bcvk libvirt ssh` - SSH into domains
//! - Domain lifecycle management (start/stop/rm/inspect)

use integration_tests::integration_test;
use itest::TestResult;
use scopeguard::defer;
use xshell::cmd;

use crate::{
    check_journal_coverage, get_bck_command, get_test_image, poll_until, shell,
    LIBVIRT_INTEGRATION_TEST_LABEL,
};
use bcvk::xml_utils::parse_xml_dom;

/// Generate a random alphanumeric suffix for VM names to avoid collisions
fn random_suffix() -> String {
    use rand::{distr::Alphanumeric, RngExt};
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(8)
        .map(char::from)
        .collect()
}

/// Test libvirt list functionality (lists domains)
fn test_libvirt_list_functionality() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;

    let stdout = cmd!(sh, "{bck} libvirt list").read()?;

    // Should show domain listing format
    assert!(
        stdout.contains("NAME")
            || stdout.contains("No VMs found")
            || stdout.contains("No running VMs found"),
        "Should show domain listing format or empty message"
    );

    println!("libvirt list functionality tested");
    Ok(())
}
integration_test!(test_libvirt_list_functionality);

/// Test libvirt list with JSON output
fn test_libvirt_list_json_output() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;

    let stdout = cmd!(sh, "{bck} libvirt list --format json").read()?;

    // Should be valid JSON
    let json_result: std::result::Result<serde_json::Value, _> = serde_json::from_str(&stdout);
    assert!(
        json_result.is_ok(),
        "libvirt list --format json should produce valid JSON: {}",
        stdout
    );
    println!("libvirt list --format json produced valid JSON");

    println!("libvirt list JSON output tested");
    Ok(())
}
integration_test!(test_libvirt_list_json_output);

/// Test domain resource configuration options
fn test_libvirt_run_resource_options() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;

    // Test various resource configurations are accepted syntactically
    let resource_tests: Vec<&[&str]> = vec![
        &["--memory", "1G", "--cpus", "1"],
        &["--memory", "4G", "--cpus", "4"],
        &["--memory", "2048M", "--cpus", "2"],
    ];

    for resources in resource_tests {
        let stdout = cmd!(sh, "{bck} libvirt run {resources...} --help").read()?;

        assert!(
            stdout.contains("Usage") || stdout.contains("USAGE"),
            "Should show help output when using --help"
        );
    }

    println!("libvirt run resource options validated");
    Ok(())
}
integration_test!(test_libvirt_run_resource_options);

/// Test domain networking configuration
fn test_libvirt_run_networking() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;

    let network_configs: Vec<&[&str]> = vec![
        &["--network", "user"],
        &["--network", "bridge"],
        &["--network", "none"],
    ];

    for network in network_configs {
        let stdout = cmd!(sh, "{bck} libvirt run {network...} --help").read()?;

        assert!(
            stdout.contains("Usage") || stdout.contains("USAGE"),
            "Should show help output when using --help"
        );
    }

    println!("libvirt run networking options validated");
    Ok(())
}
integration_test!(test_libvirt_run_networking);

/// Test SSH integration with created domains (syntax only)
fn test_libvirt_ssh_integration() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;

    // Test that SSH command integration works syntactically
    let output = cmd!(sh, "{bck} libvirt ssh test-domain -- echo hello")
        .ignore_status()
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);

    // Will likely fail since no domain exists, but should not crash
    if !output.status.success() {
        // Should fail gracefully with domain-related error
        assert!(
            stderr.contains("domain") || stderr.contains("connect") || stderr.contains("ssh"),
            "SSH integration should fail gracefully: {}",
            stderr
        );
    }

    println!("libvirt SSH integration tested");
    Ok(())
}
integration_test!(test_libvirt_ssh_integration);

/// Comprehensive workflow test: creates a VM and tests multiple features
/// This consolidates several smaller tests to reduce expensive disk image creation
fn test_libvirt_comprehensive_workflow() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;
    let test_image = get_test_image();
    let label = LIBVIRT_INTEGRATION_TEST_LABEL;

    // Generate unique domain name for this test
    let domain_name = format!("test-workflow-{}", random_suffix());

    println!(
        "Testing comprehensive libvirt workflow for domain: {}",
        domain_name
    );

    // Cleanup any existing domain with this name
    cleanup_domain(&domain_name);

    // Set up cleanup guard that will run on scope exit
    defer! {
        cleanup_domain(&domain_name);
    }

    // Create domain with multiple features: instancetype, labels, SSH
    println!("Creating libvirt domain with instancetype and labels...");
    cmd!(
        sh,
        "{bck} libvirt run --name {domain_name} --label {label} --label test-workflow --itype u1.small --filesystem ext4 {test_image}"
    )
    .run()?;

    println!("Successfully created domain: {}", domain_name);

    // Test 1: Verify instancetype configuration (u1.small: 1 vcpu, 2048 MB)
    println!("Test 1: Verifying instancetype configuration...");
    let inspect_stdout = cmd!(sh, "{bck} libvirt inspect --format xml {domain_name}").read()?;
    let dom = parse_xml_dom(&inspect_stdout).expect("Failed to parse domain XML");

    let vcpu_node = dom.find("vcpu").expect("vcpu element not found");
    let vcpus: u32 = vcpu_node.text.parse().expect("Failed to parse vcpu count");
    assert_eq!(vcpus, 1, "u1.small should have 1 vCPU, got {}", vcpus);
    println!("✓ vCPUs correctly set to: {}", vcpus);

    let memory_node = dom.find("memory").expect("memory element not found");
    let memory_kb: u64 = memory_node.text.parse().expect("Failed to parse memory");
    let memory_mb = memory_kb / 1024;
    assert_eq!(
        memory_mb, 2048,
        "u1.small should have 2048 MB, got {} MB",
        memory_mb
    );
    println!("✓ Memory correctly set to: {} MB", memory_mb);

    // Test 2: Verify labels in domain XML
    println!("Test 2: Verifying label functionality...");
    let sh = shell()?;
    let domain_xml = cmd!(sh, "virsh dumpxml {domain_name}").read()?;

    assert!(
        domain_xml.contains("bootc:label") || domain_xml.contains("<label>"),
        "Domain XML should contain label metadata"
    );
    assert!(
        domain_xml.contains(LIBVIRT_INTEGRATION_TEST_LABEL),
        "Domain XML should contain integration test label"
    );
    assert!(
        domain_xml.contains("test-workflow"),
        "Domain XML should contain workflow label"
    );
    println!("✓ Labels verified in domain XML");

    // Test 3: Verify label filtering with libvirt list
    println!("Test 3: Testing label filtering...");
    let list_stdout = cmd!(sh, "{bck} libvirt list --label test-workflow -a").read()?;
    assert!(
        list_stdout.contains(&domain_name),
        "Domain should appear in filtered list"
    );
    println!("✓ Label filtering works correctly");

    // Test 4: Verify JSON output includes SSH metadata
    println!("Test 4: Verifying JSON output with SSH metadata...");
    let list_json_stdout = cmd!(sh, "{bck} libvirt list --format json -a").read()?;
    let domains: Vec<serde_json::Value> =
        serde_json::from_str(&list_json_stdout).expect("Failed to parse JSON output");

    let test_domain = domains
        .iter()
        .find(|d| d["name"].as_str() == Some(&domain_name))
        .expect(&format!(
            "Test domain '{}' not found in JSON output",
            domain_name
        ));

    // Verify SSH metadata
    let ssh_port = test_domain["ssh_port"]
        .as_u64()
        .expect("ssh_port should be present");
    assert!(
        ssh_port > 0 && ssh_port < 65536,
        "ssh_port should be valid, got: {}",
        ssh_port
    );

    let has_ssh_key = test_domain["has_ssh_key"]
        .as_bool()
        .expect("has_ssh_key should be present");
    assert!(has_ssh_key, "has_ssh_key should be true");

    let ssh_private_key = test_domain["ssh_private_key"]
        .as_str()
        .expect("ssh_private_key should be present");
    assert!(
        ssh_private_key.contains("-----BEGIN") && ssh_private_key.contains("PRIVATE KEY-----"),
        "ssh_private_key should be valid"
    );
    println!("✓ JSON output includes valid SSH metadata");

    // Test 5: Verify VM lifecycle (already running, test inspect)
    println!("Test 5: Verifying VM is running...");
    let info = cmd!(sh, "env LC_ALL=C virsh dominfo {domain_name}").read()?;
    assert!(
        info.contains("running") || info.contains("idle"),
        "Domain should be running"
    );
    println!("✓ VM is running and accessible");

    // Test 6: Test `rm -f` stops running VMs by default
    println!("Test 6: Testing `rm -f` stops running VMs without --stop flag...");
    let rm_test_domain = create_test_vm_and_assert("test-rm", &test_image)?;

    // Verify it's running
    let rm_info = cmd!(sh, "env LC_ALL=C virsh dominfo {rm_test_domain}").read()?;
    assert!(
        rm_info.contains("running") || rm_info.contains("idle"),
        "Test VM should be running before rm test"
    );
    println!("✓ Test VM is running: {}", rm_test_domain);

    // Test rm -f WITHOUT --stop flag (should succeed and stop the VM)
    println!(
        "Running `bcvk libvirt rm -f {}` (without --stop)...",
        rm_test_domain
    );
    cmd!(sh, "{bck} libvirt rm -f {rm_test_domain}").run()?;
    println!("✓ rm -f successfully stopped and removed running VM");

    // Verify the VM is actually removed
    let domain_list = cmd!(sh, "virsh list --all --name").read()?;
    assert!(
        !domain_list.contains(&rm_test_domain),
        "VM should be removed after rm -f"
    );
    println!("✓ VM successfully removed from domain list");

    // Test 7: Test `run --replace` replaces existing VM
    println!("Test 7: Testing `run --replace` replaces existing VM...");
    let replace_test_domain = create_test_vm_and_assert("test-replace", &test_image)?;

    // Set up cleanup guard for replace_test_domain
    defer! {
        cleanup_domain(&replace_test_domain);
    }

    // Verify initial VM exists
    let initial_domain_list = cmd!(sh, "virsh list --all --name").read()?;
    assert!(
        initial_domain_list.contains(&replace_test_domain),
        "Initial VM should exist before replace"
    );
    println!("✓ Initial VM exists: {}", replace_test_domain);

    // Run with --replace flag (should replace existing VM)
    println!(
        "Running `bcvk libvirt run --replace --name {}`...",
        replace_test_domain
    );
    cmd!(
        sh,
        "{bck} libvirt run --replace --name {replace_test_domain} --label {label} --filesystem ext4 {test_image}"
    )
    .run()?;
    println!("✓ Successfully replaced VM with --replace flag");

    // Verify VM still exists with same name
    let replaced_domain_list = cmd!(sh, "virsh list --all --name").read()?;
    assert!(
        replaced_domain_list.contains(&replace_test_domain),
        "Replaced VM should exist with same name"
    );
    println!("✓ Replaced VM exists with same name");

    // Verify it's a fresh VM (should be running)
    let replaced_info = cmd!(sh, "env LC_ALL=C virsh dominfo {replace_test_domain}").read()?;
    assert!(
        replaced_info.contains("running") || replaced_info.contains("idle"),
        "Replaced VM should be running"
    );
    println!("✓ Replaced VM is running (fresh instance)");

    println!("✓ Comprehensive workflow test passed");
    Ok(())
}
integration_test!(test_libvirt_comprehensive_workflow);

/// Helper function to cleanup domain
fn cleanup_domain(domain_name: &str) {
    println!("Cleaning up domain: {}", domain_name);

    let sh = match shell() {
        Ok(sh) => sh,
        Err(_) => return,
    };

    // Stop domain if running
    let _ = cmd!(sh, "virsh destroy {domain_name}")
        .ignore_status()
        .quiet()
        .run();

    // Use bcvk libvirt rm for proper cleanup
    let bck = match get_bck_command() {
        Ok(cmd) => cmd,
        Err(_) => return,
    };

    match cmd!(sh, "{bck} libvirt rm {domain_name} --force --stop")
        .ignore_status()
        .output()
    {
        Ok(output) if output.status.success() => {
            println!("Successfully cleaned up domain: {}", domain_name);
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            println!("Cleanup warning (may be expected): {}", stderr);
        }
        Err(_) => {}
    }
}

/// Helper function to create a test VM and assert success
///
/// Creates a VM using cmd! with the given prefix and test image.
/// Returns the created domain name on success.
fn create_test_vm_and_assert(domain_prefix: &str, test_image: &str) -> anyhow::Result<String> {
    let sh = shell()?;
    let bck = get_bck_command()?;
    let label = LIBVIRT_INTEGRATION_TEST_LABEL;
    let domain_name = format!("{}-{}", domain_prefix, random_suffix());

    println!("Creating test VM: {}", domain_name);
    cmd!(
        sh,
        "{bck} libvirt run --name {domain_name} --label {label} --filesystem ext4 {test_image}"
    )
    .run()?;

    println!("✓ Test VM created: {}", domain_name);
    Ok(domain_name)
}

/// Check if libvirt supports readonly virtiofs (requires libvirt 11.0+)
/// Returns true if supported, false if not supported
fn check_libvirt_supports_readonly_virtiofs() -> anyhow::Result<bool> {
    let sh = shell()?;
    let bck = get_bck_command()?;

    println!("Checking libvirt capabilities...");
    let status_json = cmd!(sh, "{bck} libvirt status --format json").read()?;
    let status: serde_json::Value =
        serde_json::from_str(&status_json).expect("Failed to parse libvirt status JSON");

    let supports_readonly = status["supports_readonly_virtiofs"]
        .as_bool()
        .expect("Missing supports_readonly_virtiofs field in status output");

    if !supports_readonly {
        println!("Skipping test: libvirt does not support readonly virtiofs");
        println!("libvirt version: {:?}", status["version"]);
        println!("Requires libvirt 11.0+ for readonly virtiofs support");
    }

    Ok(supports_readonly)
}

/// Test VM startup and shutdown with libvirt run
fn test_libvirt_run_vm_lifecycle() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;
    let test_volume = "test-vm-lifecycle";
    let domain_name = format!("bootc-{}", test_volume);

    // Guard to ensure cleanup always runs (uses std::process::Command in Drop)
    struct VmCleanupGuard {
        domain_name: String,
        bck: String,
    }
    impl Drop for VmCleanupGuard {
        fn drop(&mut self) {
            // Try to stop the VM first
            let _ = std::process::Command::new("virsh")
                .args(["destroy", &self.domain_name])
                .output();
            // Use bcvk libvirt rm for cleanup
            let cleanup_output = std::process::Command::new(&self.bck)
                .args(["libvirt", "rm", &self.domain_name, "--force", "--stop"])
                .output();
            if let Ok(output) = cleanup_output {
                if output.status.success() {
                    println!("Cleaned up VM domain: {}", self.domain_name);
                }
            }
        }
    }

    // Cleanup any existing test domain
    let _ = cmd!(sh, "virsh destroy {domain_name}")
        .ignore_status()
        .quiet()
        .run();
    let _ = cmd!(sh, "{bck} libvirt rm {domain_name} --force --stop")
        .ignore_status()
        .quiet()
        .run();

    // Create a minimal test volume (skip if no bootc container available)
    let test_image = &get_test_image();
    let label = LIBVIRT_INTEGRATION_TEST_LABEL;

    // First try to create a domain from container image
    cmd!(
        sh,
        "{bck} libvirt run --filesystem ext4 --name {domain_name} --label {label} {test_image}"
    )
    .run()?;

    println!("Created VM domain: {}", domain_name);

    // Set up cleanup guard after successful creation
    let _guard = VmCleanupGuard {
        domain_name: domain_name.clone(),
        bck: bck.clone(),
    };

    // Verify domain is running (libvirt run starts the domain by default)
    let info = cmd!(sh, "env LC_ALL=C virsh dominfo {domain_name}").read()?;
    assert!(info.contains("State:"), "Should show domain state");
    assert!(
        info.contains("running") || info.contains("idle"),
        "Domain should be running after creation"
    );
    println!("Verified VM is running: {}", domain_name);

    // Wait a moment for VM to initialize
    std::thread::sleep(std::time::Duration::from_secs(5));

    // Stop the domain
    cmd!(sh, "virsh destroy {domain_name}").run()?;
    println!("Successfully stopped VM: {}", domain_name);

    println!("VM lifecycle test completed");
    Ok(())
}
integration_test!(test_libvirt_run_vm_lifecycle);

/// Test container storage binding functionality end-to-end
fn test_libvirt_run_bind_storage_ro() -> TestResult {
    // Check if libvirt supports readonly virtiofs (requires libvirt 11.0+)
    if !check_libvirt_supports_readonly_virtiofs()? {
        return Ok(());
    }

    let sh = shell()?;
    let bck = get_bck_command()?;
    let test_image = get_test_image();
    let label = LIBVIRT_INTEGRATION_TEST_LABEL;

    // Generate unique domain name for this test
    let domain_name = format!("test-bind-storage-{}", random_suffix());

    println!("Testing --bind-storage-ro with domain: {}", domain_name);

    // Cleanup any existing domain with this name
    cleanup_domain(&domain_name);

    // Set up cleanup guard that will run on scope exit
    defer! {
        cleanup_domain(&domain_name);
    }

    // Create domain with --bind-storage-ro flag and wait for SSH
    println!("Creating libvirt domain with --bind-storage-ro...");
    cmd!(
        sh,
        "{bck} libvirt run --name {domain_name} --label {label} --bind-storage-ro --filesystem ext4 --ssh-wait {test_image}"
    )
    .run()?;

    println!("Successfully created domain: {}", domain_name);

    // Check that the domain was created with virtiofs filesystem
    println!("Checking domain XML for virtiofs filesystem...");
    let sh = shell()?;
    let domain_xml = cmd!(sh, "virsh dumpxml {domain_name}").read()?;
    println!(
        "Domain XML snippet: {}",
        &domain_xml[..std::cmp::min(500, domain_xml.len())]
    );

    // Verify that the domain XML contains virtiofs configuration
    assert!(
        domain_xml.contains("type='virtiofs'") || domain_xml.contains("driver type='virtiofs'"),
        "Domain XML should contain virtiofs filesystem configuration"
    );

    // Verify that the filesystem has the correct tag
    assert!(
        domain_xml.contains("hoststorage") || domain_xml.contains("dir='hoststorage'"),
        "Domain XML should reference the hoststorage tag for container storage"
    );

    // Verify that the domain XML contains readonly element for virtiofs
    assert!(
        domain_xml.contains("<readonly/>"),
        "Domain XML should contain readonly element for --bind-storage-ro"
    );

    // Check metadata for bind-storage-ro configuration
    if domain_xml.contains("bootc:bind-storage-ro") {
        assert!(
            domain_xml.contains("<bootc:bind-storage-ro>true</bootc:bind-storage-ro>"),
            "Domain metadata should indicate bind-storage-ro is enabled"
        );
    }

    println!("✓ Domain XML contains expected virtiofs configuration");
    println!("✓ Container storage mount is configured as read-only");
    println!("✓ hoststorage tag is present in filesystem configuration");

    // SSH is already available due to --ssh-wait flag, VM is ready
    println!("✓ SSH is ready (via --ssh-wait)");

    // Test SSH connection and verify container storage is automatically mounted
    println!(
        "Verifying container storage is automatically mounted at /run/host-container-storage..."
    );
    cmd!(
        sh,
        "{bck} libvirt ssh {domain_name} -- ls -la /run/host-container-storage/overlay"
    )
    .run()?;

    // Verify that the mount is read-only
    println!("Verifying that the mount is read-only...");
    let ro_test_output = cmd!(
        sh,
        "{bck} libvirt ssh {domain_name} -- touch /run/host-container-storage/test-write"
    )
    .ignore_status()
    .output()?;

    assert!(
        !ro_test_output.status.success(),
        "Mount should be read-only, but write operation succeeded"
    );
    println!("✓ Mount is correctly configured as read-only.");
    println!("✓ --bind-storage-ro end-to-end test passed");
    Ok(())
}
integration_test!(test_libvirt_run_bind_storage_ro);

/// Test that STORAGE_OPTS credentials are NOT injected when --bind-storage-ro is not used
fn test_libvirt_run_no_storage_opts_without_bind_storage() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;
    let test_image = get_test_image();
    let label = LIBVIRT_INTEGRATION_TEST_LABEL;

    // Generate unique domain name for this test
    let domain_name = format!("test-no-storage-opts-{}", random_suffix());

    println!(
        "Testing that STORAGE_OPTS are not injected without --bind-storage-ro for domain: {}",
        domain_name
    );

    // Cleanup any existing domain with this name
    cleanup_domain(&domain_name);

    // Set up cleanup guard that will run on scope exit
    defer! {
        cleanup_domain(&domain_name);
    }

    // Create domain WITHOUT --bind-storage-ro flag
    println!("Creating libvirt domain without --bind-storage-ro...");
    cmd!(
        sh,
        "{bck} libvirt run --name {domain_name} --label {label} --filesystem ext4 {test_image}"
    )
    .run()?;

    println!("Successfully created domain: {}", domain_name);

    // Dump the domain XML to verify STORAGE_OPTS credentials are not present
    println!("Dumping domain XML to verify no STORAGE_OPTS credentials...");
    let sh = shell()?;
    let domain_xml = cmd!(sh, "virsh dumpxml {domain_name}").read()?;

    // Verify that the domain XML does NOT contain STORAGE_OPTS related credentials
    // The bugfix ensures storage_opts_tmpfiles_d_lines() is only added when --bind-storage-ro is true
    // These credentials appear as SMBIOS entries in the domain XML

    // Check that bcvk-storage-opts is NOT present (this is the systemd unit name)
    assert!(
        !domain_xml.contains("bcvk-storage-opts"),
        "Domain XML should NOT contain bcvk-storage-opts unit when --bind-storage-ro is not used. Found in XML."
    );
    println!("✓ Domain XML does not contain bcvk-storage-opts unit reference");

    // Check that STORAGE_OPTS environment variable is NOT present in SMBIOS credentials
    assert!(
        !domain_xml.contains("STORAGE_OPTS"),
        "Domain XML should NOT contain STORAGE_OPTS environment variable when --bind-storage-ro is not used. Found in XML."
    );
    println!("✓ Domain XML does not contain STORAGE_OPTS environment variable");

    // Verify that hoststorage virtiofs tag is NOT present
    assert!(
        !domain_xml.contains("hoststorage"),
        "Domain XML should NOT contain hoststorage virtiofs tag when --bind-storage-ro is not used. Found in XML."
    );
    println!("✓ Domain XML does not contain hoststorage virtiofs filesystem");

    // Verify that bind-storage-ro metadata is NOT present
    assert!(
        !domain_xml.contains("bootc:bind-storage-ro"),
        "Domain XML should NOT contain bind-storage-ro metadata when flag is not used. Found in XML."
    );
    println!("✓ Domain XML does not contain bind-storage-ro metadata");

    // Verify that firmware debug log (isa-debugcon) is NOT present by default.
    // Verbose OVMF firmware causes debug spam (e.g. VirtioSerialIoGetControl)
    // when this device is present, so it must be opt-in via --firmware-log.
    if std::env::consts::ARCH == "x86_64" {
        assert!(
            !domain_xml.contains("isa-debugcon"),
            "Domain XML should NOT contain isa-debugcon by default (use --firmware-log to enable)"
        );
        println!(
            "✓ Domain XML does not contain isa-debugcon (firmware debug log disabled by default)"
        );
    }

    println!("✓ Test passed: default domain config has no unexpected extras");
    Ok(())
}
integration_test!(test_libvirt_run_no_storage_opts_without_bind_storage);

/// Test print-firmware command (hidden debugging command)
fn test_libvirt_print_firmware() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;

    // Test YAML output (default)
    let stdout = cmd!(sh, "{bck} libvirt print-firmware").read()?;

    // Verify YAML output contains expected fields
    assert!(
        stdout.contains("architecture:"),
        "YAML output should contain architecture field"
    );

    println!("libvirt print-firmware YAML output:\n{}", stdout);

    // Test JSON output
    let json_stdout = cmd!(sh, "{bck} libvirt print-firmware --format json").read()?;

    // Verify it's valid JSON
    let json_value: serde_json::Value = serde_json::from_str(&json_stdout)
        .expect("libvirt print-firmware --format json should produce valid JSON");

    assert!(
        json_value.get("architecture").is_some(),
        "JSON output should contain architecture field"
    );

    println!("libvirt print-firmware JSON output:\n{}", json_stdout);

    println!("libvirt print-firmware test passed");
    Ok(())
}
integration_test!(test_libvirt_print_firmware);

/// Test error handling for invalid configurations
fn test_libvirt_error_handling() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;

    let error_cases: Vec<(&[&str], &str)> = vec![
        // Missing required arguments
        (&["libvirt", "run"], "missing image"),
        (&["libvirt", "ssh"], "missing domain"),
        // Invalid resource specs
        (
            &["libvirt", "run", "--memory", "invalid", "test-image"],
            "invalid memory",
        ),
        // Invalid format
        (&["libvirt", "list", "--format", "bad"], "invalid format"),
    ];

    for (args, error_desc) in error_cases {
        let output = cmd!(sh, "{bck} {args...}").ignore_status().output()?;

        assert!(
            !output.status.success(),
            "Should fail for case: {}",
            error_desc
        );

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.is_empty(),
            "Should have error message for case: {}",
            error_desc
        );
    }

    println!("libvirt error handling validated");
    Ok(())
}
integration_test!(test_libvirt_error_handling);

/// Test transient VM functionality
fn test_libvirt_run_transient_vm() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;
    let test_image = get_test_image();
    let label = LIBVIRT_INTEGRATION_TEST_LABEL;

    // Generate unique domain name for this test
    let domain_name = format!("test-transient-{}", random_suffix());

    println!("Testing transient VM with domain: {}", domain_name);

    // Cleanup any existing domain with this name
    cleanup_domain(&domain_name);

    // For transient VMs, the domain is automatically removed when stopped,
    // so we use a defer guard only for cleanup on early error
    defer! {
        cleanup_domain(&domain_name);
    }

    // Create transient domain
    println!("Creating transient libvirt domain...");
    cmd!(
        sh,
        "{bck} libvirt run --name {domain_name} --label {label} --transient --filesystem ext4 {test_image}"
    )
    .run()?;

    println!("Successfully created transient domain: {}", domain_name);

    let sh = shell()?;

    // Verify domain is transient using virsh dominfo
    println!("Verifying domain is marked as transient...");
    let dominfo = cmd!(sh, "env LC_ALL=C virsh dominfo {domain_name}").read()?;
    println!("Domain info:\n{}", dominfo);

    // Verify "Persistent: no" appears in dominfo
    assert!(
        dominfo.contains("Persistent:") && dominfo.contains("no"),
        "Domain should be marked as non-persistent (transient). dominfo: {}",
        dominfo
    );
    println!("✓ Domain is correctly marked as transient (Persistent: no)");

    // Verify domain XML contains transient disk element
    println!("Checking domain XML for transient disk configuration...");
    let domain_xml = cmd!(sh, "virsh dumpxml {domain_name}").read()?;

    // Parse the XML properly using our XML parser
    let xml_dom = parse_xml_dom(&domain_xml).expect("Failed to parse domain XML");

    // Verify domain XML contains transient disk element
    let has_transient = xml_dom.find("transient").is_some();
    assert!(
        has_transient,
        "Domain XML should contain transient disk element"
    );
    println!("✓ Domain XML contains transient disk element");

    // Extract the base disk path from the domain XML using proper XML parsing
    let base_disk_path = xml_dom
        .find("source")
        .and_then(|source_node| source_node.attributes.get("file"))
        .map(|s| s.to_string());

    println!("Base disk path: {:?}", base_disk_path);

    // Stop the domain (this should make it disappear since it's transient)
    println!("Stopping transient domain (should disappear)...");
    cmd!(sh, "virsh destroy {domain_name}").run()?;

    // Poll for domain disappearance with timeout
    println!("Verifying domain has disappeared...");
    let start_time = std::time::Instant::now();
    let timeout = std::time::Duration::from_secs(10);
    let mut domain_disappeared = false;

    while start_time.elapsed() < timeout {
        let domain_list = cmd!(sh, "virsh list --all --name").ignore_status().read()?;
        if !domain_list.contains(&domain_name) {
            domain_disappeared = true;
            break;
        }

        // Wait briefly before checking again
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    assert!(
        domain_disappeared,
        "Transient domain should have disappeared after shutdown within {} seconds",
        timeout.as_secs()
    );
    println!("✓ Transient domain disappeared after shutdown");

    // Verify base disk still exists (only the overlay was removed)
    if let Some(ref disk_path) = base_disk_path {
        println!("Verifying base disk still exists: {}", disk_path);
        let disk_exists = std::path::Path::new(disk_path).exists();
        assert!(
            disk_exists,
            "Base disk should still exist after transient domain shutdown"
        );
        println!("✓ Base disk still exists (not deleted)");
    }

    println!("✓ Transient VM test passed");
    Ok(())
}
integration_test!(test_libvirt_run_transient_vm);

/// Test transient VM with --replace functionality
///
/// This tests that `bcvk libvirt run --transient --replace` works correctly:
/// 1. Create a transient VM
/// 2. Replace it with another transient VM using --replace
/// 3. Verify the replacement works (no errors about undefine on transient domains)
fn test_libvirt_run_transient_replace() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;
    let test_image = get_test_image();
    let label = LIBVIRT_INTEGRATION_TEST_LABEL;

    // Generate unique domain name for this test
    let domain_name = format!("test-transient-replace-{}", random_suffix());

    println!(
        "Testing transient VM with --replace, domain: {}",
        domain_name
    );

    // Cleanup any existing domain with this name
    cleanup_domain(&domain_name);

    // Set up cleanup guard that will run on scope exit
    defer! {
        cleanup_domain(&domain_name);
    }

    // Create initial transient domain
    println!("Creating initial transient domain...");
    cmd!(
        sh,
        "{bck} libvirt run --name {domain_name} --label {label} --transient --filesystem ext4 {test_image}"
    )
    .run()?;
    println!("✓ Initial transient domain created: {}", domain_name);

    let sh = shell()?;

    // Verify domain is transient
    let dominfo = cmd!(sh, "env LC_ALL=C virsh dominfo {domain_name}").read()?;
    assert!(
        dominfo.contains("Persistent:") && dominfo.contains("no"),
        "Domain should be transient. dominfo: {}",
        dominfo
    );
    println!("✓ Initial domain is transient (Persistent: no)");

    // Now replace the transient domain with another transient domain
    println!("Replacing transient domain with --transient --replace...");
    cmd!(
        sh,
        "{bck} libvirt run --name {domain_name} --label {label} --transient --replace --filesystem ext4 {test_image}"
    )
    .run()?;
    println!("✓ Successfully replaced transient domain");

    // Verify the new domain exists and is transient
    let dominfo = cmd!(sh, "env LC_ALL=C virsh dominfo {domain_name}").read()?;
    assert!(
        dominfo.contains("Persistent:") && dominfo.contains("no"),
        "Replaced domain should still be transient. dominfo: {}",
        dominfo
    );
    println!("✓ Replaced domain is transient (Persistent: no)");

    // Verify it's running
    assert!(
        dominfo.contains("running") || dominfo.contains("idle"),
        "Replaced transient domain should be running. dominfo: {}",
        dominfo
    );
    println!("✓ Replaced transient domain is running");
    println!("✓ Transient --replace test passed");
    Ok(())
}
integration_test!(test_libvirt_run_transient_replace);

/// Test automatic bind mount functionality with systemd mount units
/// Also validates kernel argument (--karg) functionality
fn test_libvirt_run_bind_mounts() -> TestResult {
    use camino::Utf8Path;
    use std::fs;
    use tempfile::TempDir;

    // Check if libvirt supports readonly virtiofs (requires libvirt 11.0+)
    if !check_libvirt_supports_readonly_virtiofs()? {
        return Ok(());
    }

    let sh = shell()?;
    let bck = get_bck_command()?;
    let test_image = get_test_image();
    let label = LIBVIRT_INTEGRATION_TEST_LABEL;

    // Generate unique domain name for this test
    let domain_name = format!("test-bind-mounts-{}", random_suffix());

    println!("Testing bind mounts and kargs with domain: {}", domain_name);

    // Create temporary directories for testing bind mounts
    let rw_dir = TempDir::new().expect("Failed to create read-write temp directory");
    let rw_dir_path = Utf8Path::from_path(rw_dir.path()).expect("rw dir path is not utf8");
    let rw_test_file = rw_dir_path.join("rw-test.txt");
    fs::write(&rw_test_file, "read-write content").expect("Failed to write rw test file");

    let ro_dir = TempDir::new().expect("Failed to create read-only temp directory");
    let ro_dir_path = Utf8Path::from_path(ro_dir.path()).expect("ro dir path is not utf8");
    let ro_test_file = ro_dir_path.join("ro-test.txt");
    fs::write(&ro_test_file, "read-only content").expect("Failed to write ro test file");

    println!("RW directory: {}", rw_dir_path);
    println!("RO directory: {}", ro_dir_path);

    // Cleanup any existing domain with this name
    cleanup_domain(&domain_name);

    // Set up cleanup guard that will run on scope exit
    defer! {
        cleanup_domain(&domain_name);
    }

    // Create domain with bind mounts and test karg
    println!("Creating libvirt domain with bind mounts and karg...");
    let rw_bind = format!("{}:/var/mnt/test-rw", rw_dir_path);
    let ro_bind = format!("{}:/var/mnt/test-ro", ro_dir_path);

    // Use --ssh-wait to properly wait for VM to be ready instead of arbitrary sleep
    cmd!(
        sh,
        "{bck} libvirt run --name {domain_name} --label {label} --filesystem ext4 --ssh-wait --karg bcvk.test-install-karg=1 --bind {rw_bind} --bind-ro {ro_bind} {test_image}"
    )
    .run()?;

    println!("Successfully created domain: {}", domain_name);

    // Check domain XML for virtiofs filesystems and SMBIOS credentials
    println!("Checking domain XML for virtiofs and SMBIOS credentials...");
    let sh = shell()?;
    let domain_xml = cmd!(sh, "virsh dumpxml {domain_name}").read()?;

    // Verify virtiofs filesystems are present
    assert!(
        domain_xml.contains("type='virtiofs'") || domain_xml.contains("driver type='virtiofs'"),
        "Domain XML should contain virtiofs filesystem configuration"
    );

    // Verify SMBIOS credentials are injected
    assert!(
        domain_xml.contains("systemd.extra-unit"),
        "Domain XML should contain systemd.extra-unit SMBIOS credentials for mount units"
    );

    println!("✓ Domain XML contains virtiofs and SMBIOS credentials");

    // VM is ready (--ssh-wait ensures this), now test the mounts

    // Test read-write bind mount - verify file exists and is readable
    println!("Testing read-write bind mount...");
    let rw_read_stdout = cmd!(
        sh,
        "{bck} libvirt ssh {domain_name} -- cat /var/mnt/test-rw/rw-test.txt"
    )
    .read()?;

    assert!(
        rw_read_stdout.contains("read-write content"),
        "Should read correct content from rw bind mount"
    );
    println!("✓ RW bind mount is readable");

    // Test write access on read-write mount
    println!("Testing write access on read-write bind mount...");
    let write_cmd = "echo 'new content' > /var/mnt/test-rw/write-test.txt";
    cmd!(sh, "{bck} libvirt ssh {domain_name} -- sh -c {write_cmd}").run()?;
    println!("✓ RW bind mount is writable");

    // Verify written file exists on host
    let written_file = rw_dir_path.join("write-test.txt");
    assert!(
        written_file.exists(),
        "Written file should exist on host filesystem"
    );
    println!("✓ Written file exists on host");

    // Test read-only bind mount - verify file exists and is readable
    println!("Testing read-only bind mount...");
    let ro_read_stdout = cmd!(
        sh,
        "{bck} libvirt ssh {domain_name} -- cat /var/mnt/test-ro/ro-test.txt"
    )
    .read()?;

    assert!(
        ro_read_stdout.contains("read-only content"),
        "Should read correct content from ro bind mount"
    );
    println!("✓ RO bind mount is readable");

    // Test that read-only mount rejects writes
    println!("Testing that read-only bind mount rejects writes...");
    let ro_write_cmd = "echo 'should fail' > /var/mnt/test-ro/write-test.txt 2>&1";
    let ro_write_output = cmd!(
        sh,
        "{bck} libvirt ssh {domain_name} -- sh -c {ro_write_cmd}"
    )
    .ignore_status()
    .output()?;

    assert!(
        !ro_write_output.status.success(),
        "Write to read-only bind mount should fail"
    );
    println!("✓ RO bind mount correctly rejects writes");

    // Test kernel argument was applied
    println!("Validating kernel argument...");
    let cmdline_stdout = cmd!(sh, "{bck} libvirt ssh {domain_name} -- cat /proc/cmdline").read()?;

    assert!(
        cmdline_stdout.contains("bcvk.test-install-karg=1"),
        "Expected bcvk.test-install-karg=1 in kernel cmdline.\nActual: {}",
        cmdline_stdout
    );
    println!("✓ Kernel argument validated");
    println!("✓ Bind mounts and karg test passed");
    Ok(())
}
integration_test!(test_libvirt_run_bind_mounts);

/// Test --console-log: boots a VM with a log path, then verifies the file is
/// non-empty and the domain XML contains the expected <log> element.
fn test_libvirt_run_console_log() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;
    let test_image = get_test_image();
    let label = LIBVIRT_INTEGRATION_TEST_LABEL;

    let domain_name = format!("test-console-log-{}", random_suffix());
    let log_file = tempfile::NamedTempFile::new()?;
    let log_path = log_file.path().to_str().expect("log path is not UTF-8");

    cleanup_domain(&domain_name);
    defer! { cleanup_domain(&domain_name); }

    cmd!(
        sh,
        "{bck} libvirt run --name {domain_name} --label {label} --filesystem ext4 --ssh-wait --karg=console=hvc0 --karg=systemd.journald.forward_to_console=1 --console-log {log_path} {test_image}"
    )
    .run()?;

    // console=hvc0 makes /dev/console point to hvc0; forward_to_console=1
    // then routes journald output there. "systemd" appears in every boot.
    let log_content = std::fs::read_to_string(log_file.path())?;
    assert!(log_content.contains("systemd"));

    // virsh dumpxml uses single-quoted attributes: append='on'
    let sh = shell()?;
    let domain_xml = cmd!(sh, "virsh dumpxml {domain_name}").read()?;
    let expected_log = format!("<log file='{}' append='on'/>", log_path);
    assert!(domain_xml.contains(&expected_log));

    Ok(())
}
integration_test!(test_libvirt_run_console_log);
/// Test `--log-dir=journal=DIR` for libvirt VMs.
///
/// Boots a VM with `--log-dir=journal=DIR`, waits for SSH (proving the VM has reached
/// multi-user.target), then polls `journal.json` until it contains early-boot entries,
/// confirming initrd journal capture is working.
fn test_libvirt_run_journal_output() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;
    let test_image = get_test_image();
    let label = LIBVIRT_INTEGRATION_TEST_LABEL;

    let domain_name = format!("test-journal-out-{}", random_suffix());
    let log_dir = tempfile::tempdir()?;
    let log_dir_path = log_dir
        .path()
        .to_str()
        .expect("log dir path is not UTF-8")
        .to_owned();

    cleanup_domain(&domain_name);
    defer! { cleanup_domain(&domain_name); }

    cmd!(
        sh,
        "{bck} libvirt run --name {domain_name} --label {label} --filesystem ext4 --ssh-wait --log-dir=journal={log_dir_path} {test_image}"
    )
    .run()?;

    // --ssh-wait guarantees multi-user.target was reached, but bcvk-journal-stream
    // may still be flushing.  Poll until check_journal_coverage passes.
    poll_until(
        "journal coverage (journal.json + journal-initrd.json)",
        std::time::Duration::from_secs(60),
        std::time::Duration::from_millis(500),
        || Ok(check_journal_coverage(log_dir.path()).is_ok()),
    )?;

    Ok(())
}
integration_test!(test_libvirt_run_journal_output);

/// Generate a secure boot key set (PK, KEK, db, GUID.txt) whose certificates
/// have `CN=<name>-<key>`.
fn generate_secure_boot_keys(sh: &xshell::Shell, dir: &std::path::Path, name: &str) -> TestResult {
    std::fs::create_dir_all(dir)?;
    for key in ["PK", "KEK", "db"] {
        let keyfile = dir.join(format!("{key}.key"));
        let crtfile = dir.join(format!("{key}.crt"));
        let subject = format!("/CN={name}-{key}/");
        cmd!(
            sh,
            "openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj {subject} -keyout {keyfile} -out {crtfile}"
        )
        .quiet()
        .ignore_stderr()
        .run()?;
    }
    std::fs::write(dir.join("GUID.txt"), uuid::Uuid::new_v4().to_string())?;
    Ok(())
}

/// Recreating a VM under the same name must enroll the new secure boot keys
/// rather than reuse the old VM's OVMF_VARS, and `libvirt rm` must remove
/// that file (libvirt does, as the domain's NVRAM).
fn test_libvirt_secure_boot_vars_not_reused() -> TestResult {
    let sh = shell()?;
    if cmd!(sh, "virt-fw-vars --help")
        .quiet()
        .ignore_stdout()
        .ignore_stderr()
        .run()
        .is_err()
    {
        println!("Skipping test: virt-fw-vars not found");
        return Ok(());
    }
    let bck = get_bck_command()?;
    let test_image = &get_test_image();
    let label = LIBVIRT_INTEGRATION_TEST_LABEL;
    let domain_name = format!("test-sb-vars-{}", random_suffix());
    let tmp = tempfile::TempDir::new()?;
    let (keys_a, keys_b) = (tmp.path().join("a"), tmp.path().join("b"));
    generate_secure_boot_keys(&sh, &keys_a, "bcvk-test-a")?;
    generate_secure_boot_keys(&sh, &keys_b, "bcvk-test-b")?;

    defer! {
        cleanup_domain(&domain_name);
    }

    let run_with_keys = |keys: &std::path::Path| {
        cmd!(
            sh,
            "{bck} libvirt run --filesystem ext4 --name {domain_name} --label {label} --secure-boot-keys {keys} {test_image}"
        )
        .run()
    };
    // Returns the NVRAM path and the enrolled PK's subject
    let enrolled_pk = || -> anyhow::Result<(String, String)> {
        let xml = cmd!(sh, "virsh dumpxml {domain_name}").read()?;
        let dom = parse_xml_dom(&xml).map_err(|e| anyhow::anyhow!("parsing domain XML: {e}"))?;
        let nvram = dom
            .find("nvram")
            .map(|n| n.text_content().trim().to_owned())
            .filter(|p| !p.is_empty())
            .ok_or_else(|| anyhow::anyhow!("no nvram path in domain XML"))?;
        let vars = cmd!(sh, "virt-fw-vars -i {nvram} --print --verbose")
            .ignore_stderr()
            .read()?;
        let subject = vars
            .lines()
            .skip_while(|l| !l.starts_with("name=PK "))
            .find_map(|l| l.trim().strip_prefix("subject "))
            .ok_or_else(|| anyhow::anyhow!("no PK enrolled in {nvram}"))?
            .to_owned();
        Ok((nvram, subject))
    };

    run_with_keys(&keys_a)?;
    let (nvram, subject) = enrolled_pk()?;
    assert_eq!(subject, "CN=bcvk-test-a-PK");
    let stale = tmp.path().join("stale_VARS.fd");
    std::fs::copy(&nvram, &stale)?;

    cmd!(sh, "{bck} libvirt rm --force --stop {domain_name}").run()?;
    assert!(
        !std::path::Path::new(&nvram).exists(),
        "libvirt rm left {nvram} behind"
    );

    // Put the old file back, as an older bcvk or a transient VM leaves it
    std::fs::copy(&stale, &nvram)?;
    run_with_keys(&keys_b)?;
    let (_, subject) = enrolled_pk()?;
    assert_eq!(subject, "CN=bcvk-test-b-PK");

    Ok(())
}
integration_test!(test_libvirt_secure_boot_vars_not_reused);

/// Test that `rm` can remove a domain with a managed save image
fn test_libvirt_rm_managed_save_domain() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;
    let domain_name = create_test_vm_and_assert("test-rm-saved", &get_test_image())?;
    defer! {
        cleanup_domain(&domain_name);
    }

    // Simulate libvirt auto-saving a persistent session VM on host shutdown
    cmd!(sh, "virsh managedsave {domain_name}").run()?;

    let info = cmd!(sh, "env LC_ALL=C virsh dominfo {domain_name}").read()?;
    let line = info
        .lines()
        .find(|l| l.starts_with("Managed save:"))
        .expect("dominfo should report Managed save");
    assert!(
        line.trim().ends_with("yes"),
        "expected a managed save image, got: {line}"
    );

    cmd!(sh, "{bck} libvirt rm --force --stop {domain_name}").run()?;
    let list = cmd!(sh, "virsh list --all --name").read()?;
    assert!(!list.lines().any(|l| l.trim() == domain_name));
    Ok(())
}
integration_test!(test_libvirt_rm_managed_save_domain);

/// Test that `rm-all` can remove a domain with a managed save image
fn test_libvirt_rm_all_managed_save_domain() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;
    let test_image = get_test_image();
    let domain_name = format!("test-rm-all-saved-{}", random_suffix());
    defer! {
        cleanup_domain(&domain_name);
    }

    // Label unique to this test, to avoid removing other tests' VMs
    let rm_all_label = "test-rm-all-saved";

    // Keep the integration label too as a safety net if this test fails to cleanup
    cmd!(
        sh,
        "{bck} libvirt run --name {domain_name} --label {LIBVIRT_INTEGRATION_TEST_LABEL} --label {rm_all_label} --memory 512M --cpus 1 --filesystem ext4 {test_image}"
    )
    .run()?;

    cmd!(sh, "virsh managedsave {domain_name}").run()?;

    let info = cmd!(sh, "env LC_ALL=C virsh dominfo {domain_name}").read()?;
    let line = info
        .lines()
        .find(|l| l.starts_with("Managed save:"))
        .expect("dominfo should report Managed save");
    assert!(
        line.trim().ends_with("yes"),
        "expected a managed save image, got: {line}"
    );

    cmd!(
        sh,
        "{bck} libvirt rm-all --force --stop --label {rm_all_label}"
    )
    .run()?;
    let list = cmd!(sh, "virsh list --all --name").read()?;
    assert!(!list.lines().any(|l| l.trim() == domain_name));
    Ok(())
}
integration_test!(test_libvirt_rm_all_managed_save_domain);

/// Return the (source file, serial) of each `--extra-disk` disk in a domain's XML, in order
///
/// bcvk records their serials in its `bootc:extra-disk-serials` metadata.
fn extra_disks_in_domain_xml(domain_name: &str) -> anyhow::Result<Vec<(String, String)>> {
    let sh = shell()?;
    let xml = cmd!(sh, "virsh dumpxml {domain_name}").read()?;
    let dom = parse_xml_dom(&xml).map_err(|e| anyhow::anyhow!("parsing domain XML: {e}"))?;
    let serials = dom
        .find("bootc:extra-disk-serials")
        .ok_or_else(|| anyhow::anyhow!("no bootc:extra-disk-serials in domain XML"))?;
    let devices = dom
        .find("devices")
        .ok_or_else(|| anyhow::anyhow!("no devices in domain XML"))?;
    serials
        .text_content()
        .split(',')
        .map(|serial| {
            devices
                .children
                .iter()
                .filter(|n| n.name == "disk")
                .find(|disk| {
                    disk.find("serial")
                        .is_some_and(|s| s.text_content() == serial)
                })
                .and_then(|disk| disk.find("source")?.attributes.get("file").cloned())
                .map(|source| (source, serial.to_owned()))
                .ok_or_else(|| anyhow::anyhow!("no disk with serial {serial} in domain XML"))
        })
        .collect()
}

/// Test `--extra-disk`: blank disks with the given or default serials, usable
/// in the guest by those, and removed with the VM by `libvirt rm`
fn test_libvirt_run_extra_disks() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;
    let test_image = get_test_image();
    let label = LIBVIRT_INTEGRATION_TEST_LABEL;
    let domain_name = format!("test-extra-disks-{}", random_suffix());

    defer! {
        cleanup_domain(&domain_name);
    }

    cmd!(
        sh,
        "{bck} libvirt run --name {domain_name} --label {label} --filesystem ext4 --extra-disk 2G:var --extra-disk 1G --ssh-wait {test_image}"
    )
    .run()?;

    let extra_disks = extra_disks_in_domain_xml(&domain_name)?;
    let serials: Vec<_> = extra_disks.iter().map(|(_, s)| s.as_str()).collect();
    assert_eq!(serials, ["var", "bcvk-extra-1"]);
    for (path, _) in &extra_disks {
        assert!(
            path.ends_with(".qcow2") && std::path::Path::new(path).exists(),
            "extra disk image {path} should exist in the pool"
        );
    }

    // The guest sees them by serial, with their sizes. Their /dev/vdX names
    // depend on the guest's probe order, so they aren't checked.
    let script = "set -eu
        for serial in var bcvk-extra-1; do
            lsblk --bytes --nodeps --noheadings --output SIZE,SERIAL /dev/disk/by-id/virtio-$serial
        done";
    let lsblk = cmd!(sh, "{bck} libvirt ssh {domain_name} -- sh -c {script}").read()?;
    let lsblk: Vec<Vec<&str>> = lsblk
        .lines()
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(
        lsblk,
        [["2147483648", "var"], ["1073741824", "bcvk-extra-1"]]
    );

    // And they're usable by those names
    let script = "set -eu
        mkfs.xfs -q /dev/disk/by-id/virtio-var
        mkdir -p /run/extra
        mount /dev/disk/by-id/virtio-var /run/extra
        echo hello > /run/extra/test
        findmnt -no FSTYPE /run/extra";
    let fstype = cmd!(sh, "{bck} libvirt ssh {domain_name} -- sh -c {script}").read()?;
    assert_eq!(fstype.trim(), "xfs");

    // inspect reports them
    let inspect = cmd!(sh, "{bck} libvirt inspect --format json {domain_name}").read()?;
    let inspect: serde_json::Value = serde_json::from_str(&inspect)?;
    let expected_paths: Vec<_> = extra_disks.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(inspect["extra_disks"], serde_json::json!(expected_paths));

    cmd!(sh, "{bck} libvirt rm --force --stop {domain_name}").run()?;
    for (path, _) in &extra_disks {
        assert!(
            !std::path::Path::new(path).exists(),
            "libvirt rm left {path} behind"
        );
    }
    Ok(())
}
integration_test!(test_libvirt_run_extra_disks);

/// Test that a transient VM's extra disks work but leave nothing in the pool
fn test_libvirt_run_transient_extra_disk() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;
    let test_image = get_test_image();
    let label = LIBVIRT_INTEGRATION_TEST_LABEL;
    let domain_name = format!("test-transient-extra-disk-{}", random_suffix());

    defer! {
        cleanup_domain(&domain_name);
    }

    cmd!(
        sh,
        "{bck} libvirt run --name {domain_name} --label {label} --transient --filesystem ext4 --extra-disk 1G:scratch --ssh-wait {test_image}"
    )
    .run()?;

    let extra_disks = extra_disks_in_domain_xml(&domain_name)?;
    assert_eq!(extra_disks.len(), 1);
    let (path, serial) = &extra_disks[0];
    assert_eq!(serial, "scratch");
    assert!(
        !std::path::Path::new(path).exists(),
        "transient VM's extra disk {path} should already be gone from the pool"
    );

    // The running VM still has it
    let script = "set -eu
        disk=/dev/disk/by-id/virtio-scratch
        echo bcvk-test | dd of=$disk oflag=direct,sync bs=512 conv=sync status=none
        dd if=$disk iflag=direct bs=512 count=1 status=none | head -n1";
    let read_back = cmd!(sh, "{bck} libvirt ssh {domain_name} -- sh -c {script}").read()?;
    assert_eq!(read_back.trim(), "bcvk-test");
    Ok(())
}
integration_test!(test_libvirt_run_transient_extra_disk);

/// Test that a VM that fails to start keeps its extra disks, so that it can
/// be started later, and that `libvirt rm` then removes them
fn test_libvirt_run_extra_disk_start_failure() -> TestResult {
    let sh = shell()?;
    let bck = get_bck_command()?;
    let test_image = get_test_image();
    let label = LIBVIRT_INTEGRATION_TEST_LABEL;
    let domain_name = format!("test-extra-disk-start-{}", random_suffix());

    defer! {
        cleanup_domain(&domain_name);
    }

    // Hold a port that the VM forwards, so that QEMU fails to start
    let listener = std::net::TcpListener::bind("0.0.0.0:0")?;
    let port = listener.local_addr()?.port().to_string();
    let port_mapping = format!("{port}:80");
    let result = cmd!(
        sh,
        "{bck} libvirt run --name {domain_name} --label {label} --filesystem ext4 --port {port_mapping} --extra-disk 1G:data {test_image}"
    )
    .run();
    assert!(
        result.is_err(),
        "libvirt run should fail to start the VM while port {port} is taken"
    );

    let list = cmd!(sh, "virsh list --all --name").read()?;
    assert!(
        list.lines().any(|l| l.trim() == domain_name),
        "the VM should stay defined after failing to start"
    );
    let extra_disks = extra_disks_in_domain_xml(&domain_name)?;
    assert_eq!(extra_disks.len(), 1);
    let (path, serial) = &extra_disks[0];
    assert_eq!(serial, "data");
    assert!(
        std::path::Path::new(path).exists(),
        "the VM's extra disk {path} should be kept"
    );

    drop(listener);
    cmd!(sh, "{bck} libvirt start {domain_name}").run()?;
    let state = cmd!(sh, "virsh domstate {domain_name}").read()?;
    assert_eq!(state.trim(), "running");

    cmd!(sh, "{bck} libvirt rm --force --stop {domain_name}").run()?;
    assert!(
        !std::path::Path::new(path).exists(),
        "libvirt rm left {path} behind"
    );
    Ok(())
}
integration_test!(test_libvirt_run_extra_disk_start_failure);
