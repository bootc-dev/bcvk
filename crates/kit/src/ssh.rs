//! SSH integration for bcvk VMs

use camino::{Utf8Path, Utf8PathBuf};
use color_eyre::{eyre::eyre, Result};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use tracing::debug;

use crate::CONTAINER_STATEDIR;

pub use crate::ssh_options::{CommonSshOptions, SshConnectionOptions};

/// Combine multiple command arguments into a properly escaped shell command string
///
/// This is necessary because SSH protocol sends commands as strings, not argument arrays.
/// When bcvk receives multiple arguments like ["/bin/sh", "-c", "echo hello; sleep 5"],
/// they must be combined into a single string that will be correctly interpreted by the
/// remote shell.
///
/// Uses the `shlex` crate for robust POSIX shell escaping.
pub fn shell_escape_command(args: &[String]) -> Result<String, shlex::QuoteError> {
    shlex::try_join(args.iter().map(|s| s.as_str()))
}

/// Represents an SSH keypair with file paths and public key content
#[derive(Debug, Clone)]
pub struct SshKeyPair {
    /// Path to the private key file
    #[allow(dead_code)]
    pub private_key_path: Utf8PathBuf,
    /// Path to the public key file (typically private_key_path + ".pub")
    pub public_key_path: Utf8PathBuf,
}

/// Generate a new RSA SSH keypair in the specified directory
///
/// Creates a new 4096-bit RSA SSH keypair using the system's `ssh-keygen` command.
/// The private key is created with secure permissions (0600) and no passphrase to
/// enable automated use cases.
pub fn generate_ssh_keypair(output_dir: &Utf8Path, key_name: &str) -> Result<SshKeyPair> {
    // Create output directory if it doesn't exist
    fs::create_dir_all(output_dir.as_std_path())?;

    let private_key_path = output_dir.join(key_name);
    let public_key_path = output_dir.join(format!("{}.pub", key_name));

    debug!("Generating SSH keypair at {:?}", private_key_path);

    // Generate RSA key with ssh-keygen
    let output = Command::new("ssh-keygen")
        .args([
            "-t",
            "rsa",
            "-b",
            "4096", // Use 4096-bit RSA for security
            "-f",
            private_key_path.as_str(),
            "-N",
            "", // No passphrase
            "-C",
            &format!("bcvk-{}", key_name), // Comment
        ])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(eyre!("ssh-keygen failed: {}", stderr));
    }

    // Set secure permissions on private key
    let metadata = fs::metadata(private_key_path.as_std_path())?;
    let mut permissions = metadata.permissions();
    permissions.set_mode(0o600); // Read/write for owner only
    fs::set_permissions(private_key_path.as_std_path(), permissions)?;

    debug!("Generated SSH keypair successfully");

    Ok(SshKeyPair {
        private_key_path,
        public_key_path,
    })
}

/// Generate the default SSH keypair in the bcvk state directory.
///
/// Convenience wrapper around [`generate_ssh_keypair`] using the standard
/// bcvk key location and name.
pub fn generate_default_keypair() -> Result<SshKeyPair> {
    generate_ssh_keypair(Utf8Path::new(CONTAINER_STATEDIR), "ssh")
}

/// Connect to VM via container-based SSH access
///
/// Establishes an SSH connection to a VM by executing SSH commands inside the
/// container that hosts the VM. This is the primary connection method for bcvk
/// VMs and provides isolated, secure access without requiring direct host network
/// configuration.
///
/// # Arguments
///
/// * `container_name` - Name of the podman container hosting the VM
/// * `args` - Additional arguments to pass to the SSH command
/// * `options` - SSH connection configuration options
///
/// # Example
///
/// ```rust,no_run
/// use bootc_kit::ssh::{connect, SshConnectionOptions};
///
/// // Interactive SSH session with default options
/// connect("bootc-vm-abc123", vec![], &SshConnectionOptions::default())?;
///
/// // Run a specific command
/// let args = vec!["systemctl".to_string(), "status".to_string()];
/// connect("bootc-vm-abc123", args, &SshConnectionOptions::default())?;
/// ```
/// Build the `podman exec ... ssh ...` command for a container.
///
/// Shared between [`connect`] (interactive/passthrough) and
/// [`connect_captured`] (output capture for IPC).
fn build_podman_ssh_command(
    container_name: &str,
    args: &[String],
    options: &SshConnectionOptions,
) -> Result<Command> {
    let mut cmd = Command::new("podman");
    if options.allocate_tty {
        cmd.args(["exec", "-it", "--", container_name, "ssh"]);
    } else {
        cmd.args(["exec", "--", container_name, "ssh"]);
    }

    // Before our own options, since ssh keeps the first value it sees
    cmd.args(&options.client_args);

    let keypath = Utf8Path::new("/run/tmproot")
        .join(CONTAINER_STATEDIR.trim_start_matches('/'))
        .join("ssh");
    cmd.args(["-i", keypath.as_str()]);

    options.common.apply_to_command(&mut cmd);
    cmd.args(["-o", "BatchMode=yes"]);

    if options.allocate_tty {
        // Not -t, which would win over a -T or RequestTTY=no in client_args
        cmd.args(["-o", "RequestTTY=yes"]);
    }

    cmd.arg("root@127.0.0.1");
    cmd.args(["-p", "2222"]);

    let ssh_args = build_ssh_command(args)?;
    if !ssh_args.is_empty() {
        debug!("Adding SSH arguments: {:?}", ssh_args);
        cmd.args(&ssh_args);
    }

    Ok(cmd)
}

pub fn connect(
    container_name: &str,
    args: Vec<String>,
    options: &SshConnectionOptions,
) -> Result<std::process::ExitStatus> {
    debug!("Connecting to VM via container: {}", container_name);

    verify_container_running(container_name)?;

    let mut cmd = build_podman_ssh_command(container_name, &args, options)?;

    if options.suppress_output {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    } else {
        cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    }

    cmd.status()
        .map_err(|e| eyre!("Failed to execute SSH command: {}", e))
}

/// Result of running an SSH command with captured output.
#[derive(Debug)]
#[allow(dead_code)]
pub struct CapturedSshOutput {
    /// Process exit code (-1 if terminated by signal)
    pub exit_code: i32,
    /// Captured standard output
    pub stdout: String,
    /// Captured standard error
    pub stderr: String,
}

/// Execute an SSH command inside a container, capturing stdout and stderr.
///
/// Like [`connect`] but returns the output instead of passing it through
/// to the terminal. Intended for programmatic/IPC use.
#[allow(dead_code)]
pub fn connect_captured(container_name: &str, args: Vec<String>) -> Result<CapturedSshOutput> {
    debug!("Executing captured SSH in container: {}", container_name);

    verify_container_running(container_name)?;

    let options = SshConnectionOptions {
        allocate_tty: false,
        suppress_output: false,
        common: CommonSshOptions::default(),
        client_args: vec![],
    };
    let mut cmd = build_podman_ssh_command(container_name, &args, &options)?;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let output = cmd
        .output()
        .map_err(|e| eyre!("Failed to execute SSH command: {}", e))?;

    Ok(CapturedSshOutput {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Convenience function for connecting with error handling (non-zero exit = error)
///
/// `client_args` are options for the ssh client, `command` is what to run in the VM.
pub fn connect_via_container(
    container_name: &str,
    client_args: Vec<String>,
    command: Vec<String>,
) -> Result<()> {
    let options = SshConnectionOptions {
        client_args,
        ..Default::default()
    };
    let status = connect(container_name, command, &options)?;
    if !status.success() {
        return Err(eyre!(
            "SSH connection failed with exit code: {:?}",
            status.code()
        ));
    }
    Ok(())
}

/// Verify that a container exists and is running
fn verify_container_running(container_name: &str) -> Result<()> {
    let status = Command::new("podman")
        .args([
            "inspect",
            "--format",
            "{{.State.Status}}",
            "--",
            container_name,
        ])
        .output()
        .map_err(|e| eyre!("Failed to check container status: {}", e))?;

    if !status.status.success() {
        return Err(eyre!("Container '{}' not found", container_name));
    }

    let container_status = String::from_utf8_lossy(&status.stdout).trim().to_string();
    if container_status != "running" {
        return Err(eyre!(
            "Container '{}' is not running (status: {})",
            container_name,
            container_status
        ));
    }

    Ok(())
}

/// Options of ssh(1) without a value
const SSH_FLAGS: &str = "46AaCfGgKkMNnqsTtVvXxYy";
/// Options of ssh(1) that take a value
const SSH_OPTIONS: &str = "BbcDEeFIiJLlmOoPpQRSWw";

/// Options of ssh(1), collected to pass them to the ssh client.
///
/// clap has to know them all, to tell the value of an option from the
/// container name after it.
#[derive(Debug, Clone)]
pub struct SshClientArgs(pub Vec<String>);

/// An argument for each letter in `letters`, with the letter as its id
fn short_args(letters: &'static str) -> impl Iterator<Item = clap::Arg> {
    letters.char_indices().map(|(i, c)| {
        clap::Arg::new(&letters[i..i + 1])
            .short(c)
            .action(clap::ArgAction::Append)
            .hide(true)
    })
}

impl clap::Args for SshClientArgs {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        // Flags get an empty value, to have an index for each time they are given
        cmd.args(short_args(SSH_FLAGS).map(|arg| arg.num_args(0).default_missing_value("")))
            .args(short_args(SSH_OPTIONS))
    }

    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        Self::augment_args(cmd)
    }
}

impl clap::FromArgMatches for SshClientArgs {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        let mut args = Vec::new();
        for arg in short_args(SSH_FLAGS).chain(short_args(SSH_OPTIONS)) {
            let id = arg.get_id().as_str();
            let indices = matches.indices_of(id).into_iter().flatten();
            let values = matches.get_many::<String>(id).into_iter().flatten();
            args.extend(indices.zip(values).map(|(i, v)| (i, format!("-{id}{v}"))));
        }
        // Keep the order, as the last one of -t and -T wins
        args.sort();
        Ok(Self(args.into_iter().map(|(_, arg)| arg).collect()))
    }

    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

/// Build SSH command with proper argument handling
fn build_ssh_command(args: &[String]) -> Result<Vec<String>> {
    if args.is_empty() {
        return Ok(vec![]);
    }

    let mut ssh_args = vec!["--".to_string()];

    // If we have multiple arguments, we need to properly combine them into a single
    // command string that will survive shell parsing on the remote side.
    // This is because SSH protocol sends commands as strings, not argument arrays.
    if args.len() > 1 {
        // Combine arguments with proper shell escaping
        let combined_command = shell_escape_command(args)
            .map_err(|e| eyre!("Failed to escape shell command: {}", e))?;
        debug!("Combined escaped command: {}", combined_command);
        ssh_args.push(combined_command);
    } else {
        // Single argument can be passed directly
        ssh_args.extend(args.iter().cloned());
    }

    Ok(ssh_args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_generate_ssh_keypair() {
        let temp_dir = TempDir::new().unwrap();
        let key_pair =
            generate_ssh_keypair(Utf8Path::from_path(temp_dir.path()).unwrap(), "test_key")
                .unwrap();

        // Check that files exist
        assert!(key_pair.private_key_path.exists());
        assert!(key_pair.public_key_path.exists());

        let content = std::fs::read_to_string(key_pair.public_key_path.as_std_path()).unwrap();
        // Check that public key starts with expected format
        assert!(content.starts_with("ssh-rsa"));

        // Check private key permissions
        let metadata = std::fs::metadata(key_pair.private_key_path.as_std_path()).unwrap();
        let permissions = metadata.permissions();
        assert_eq!(permissions.mode() & 0o777, 0o600);
    }

    #[test]
    fn test_shell_escape_command() {
        // Single argument
        assert_eq!(shell_escape_command(&["echo".to_string()]).unwrap(), "echo");

        // Multiple simple arguments
        assert_eq!(
            shell_escape_command(&["/bin/sh".to_string(), "-c".to_string()]).unwrap(),
            "/bin/sh -c"
        );

        // Arguments with special characters - shlex uses single quotes for POSIX compliance
        let result = shell_escape_command(&[
            "/bin/sh".to_string(),
            "-c".to_string(),
            "echo hello; sleep 5; echo world".to_string(),
        ])
        .unwrap();
        assert_eq!(result, "/bin/sh -c 'echo hello; sleep 5; echo world'");

        // Test that shlex properly handles quotes and spaces
        let result2 = shell_escape_command(&[
            "echo".to_string(),
            "hello world".to_string(),
            "it's working".to_string(),
        ])
        .unwrap();
        assert_eq!(result2, "echo 'hello world' \"it's working\"");

        // Test edge case with single quotes - shlex uses double quotes
        let result3 =
            shell_escape_command(&["echo".to_string(), "don't do this".to_string()]).unwrap();
        assert_eq!(result3, "echo \"don't do this\"");

        // Test system command like in the integration test - shell operators get quoted
        let result4 = shell_escape_command(&[
            "systemctl".to_string(),
            "is-system-running".to_string(),
            "||".to_string(),
            "true".to_string(),
        ])
        .unwrap();
        assert_eq!(result4, "systemctl is-system-running '||' true");
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_ssh_command_layout() {
        let options = SshConnectionOptions {
            client_args: strings(&["-T", "-L", "8080:localhost:80"]),
            ..Default::default()
        };
        let cmd =
            build_podman_ssh_command("vm", &strings(&["systemctl", "status"]), &options).unwrap();
        let argv: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();

        // The client options come right after "ssh", before our own
        let ssh = argv.iter().position(|a| *a == "ssh").unwrap();
        assert_eq!(
            argv[ssh + 1..ssh + 5],
            ["-T", "-L", "8080:localhost:80", "-i"]
        );
        assert!(!argv.contains(&"-t"), "{argv:?}");
        assert_eq!(argv[argv.len() - 2..], ["--", "systemctl status"]);
    }
}
