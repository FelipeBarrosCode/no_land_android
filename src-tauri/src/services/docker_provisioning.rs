//! Install the desktop project's verified Linux payloads over owned, pinned SSH.
use std::{io::Read, path::Path, time::Duration};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use noland_ssh::{Connection, ExecOutput};
use sha2::{Digest, Sha256};

use super::{app_context::AppContext, docker_play, sunshine::SunshineService};
use crate::{
    errors::{AppError, AppResult},
    models::app_state::PersistedAppState,
};

const MAX_ARTIFACT: usize = 128 * 1024 * 1024;
const PREPARE_TOOLS: &str =
    include_str!("../../../streaming-images/vast-docker/prepare-native-tools.sh");
const INSTALL_ARTIFACT: &str =
    include_str!("../../../streaming-images/vast-docker/install-streaming-artifact.sh");
const INSTALL_PROOT: &str =
    include_str!("../../../streaming-images/vast-docker/install-proot-next.py");
const START_SUNSHINE: &str =
    include_str!("../../../streaming-images/vast-docker/startup-sunshine-x11.py");
const INSTALL_STORAGE: &str = include_str!("../../../scripts/runtime/install-container-storage.py");
const INSTALL_DEFAULT_APPS: &str =
    include_str!("../../../streaming-images/vast-docker/install-default-apps.py");

include!(concat!(env!("OUT_DIR"), "/mobile-docker-artifacts.rs"));

pub(crate) const fn bundled() -> bool {
    !ARTIFACTS.is_empty()
}

pub(crate) async fn provision(
    context: &AppContext,
    state: &PersistedAppState,
    connection: &Connection,
    instance_id: u64,
) -> AppResult<()> {
    // Validate the complete bundle before making any changes to the rental.
    let sunshine_package = artifact("noland-sunshine-x11-fixed.deb")?;
    let relay = artifact("noland-docker-relay-diagnostics")?;
    let proot = artifact("proot")?;
    let runtime = runtime_bundle(artifact("noland-runtime")?, artifact("proot-audit")?)?;
    let storage = tokio::task::spawn_blocking(state_agent)
        .await
        .map_err(|_| failure("Could not load the packaged Shared Storage agent"))??;
    let edid = STANDARD
        .decode(state.sunshine.headless_edid_base64.trim())
        .ok()
        .filter(|edid| !edid.is_empty())
        .ok_or_else(|| {
            AppError::InvalidInput(
                "Save a valid display EDID in Settings before provisioning Docker".into(),
            )
        })?;
    let edid = STANDARD.encode(edid);
    let sunshine = SunshineService {
        defaults: context.config.sunshine.clone(),
    };
    let config = STANDARD.encode(sunshine.render_config("nvfbc", ""));
    docker_play::check_account(context, state).await?;
    docker_play::verify_container(connection, instance_id).await?;
    let install = Install {
        context,
        state,
        connection,
        instance_id,
    };
    let arch = install.exec(
        r#"printf '%s %s %s\n' "$(uname -m)" "$(dpkg --print-architecture)" "$(getconf GNU_LIBC_VERSION)""#,
        vec![], Duration::from_secs(15),
    ).await?;
    require_supported_architecture(&arch.stdout)?;

    install.step(
        "NOLAND_DOCKER_SETUP_V1", "pass", "Docker packages",
        &format!("{PREPARE_TOOLS}\nprintf 'NOLAND_DOCKER_SETUP_V1 %s %s\\n' \"$1\" \"$(prepare_native_tools)\""),
        Duration::from_secs(220),
    ).await?;
    let command = format!(
        "python3 -I -B -c {} {instance_id} packaged",
        quote(INSTALL_PROOT)
    );
    let output = install
        .exec(&command, proot.to_vec(), Duration::from_secs(150))
        .await?;
    if output.stdout.trim_end() != format!("NOLAND_DOCKER_SETUP_V1 {instance_id} proot_next_ready")
    {
        return Err(failure("PRoot Next installation did not report readiness"));
    }
    install.step(
        "NOLAND_NVIDIA_RUNTIME_V1", "started", "NVIDIA runtime",
        r#"if timeout 7s nvidia-smi --query-gpu=driver_version --format=csv,noheader >/dev/null 2>&1; then
           printf 'NOLAND_NVIDIA_RUNTIME_V1 %s started\n' "$1"
         fi"#,
        Duration::from_secs(22),
    ).await?;
    install
        .artifact("sunshine", sunshine_package.to_vec())
        .await?;
    install.artifact("relay", relay.to_vec()).await?;
    install
        .step(
            "NOLAND_SUNSHINE_STARTUP_V1",
            "started",
            "Docker display configuration",
            &desktop_command(&config, &edid, "replace-configure", 100),
            Duration::from_secs(115),
        )
        .await?;
    install.artifact("state-agent", storage).await?;
    install
        .step(
            "NOLAND_SUNSHINE_STARTUP_V1",
            "started",
            "Docker display and Sunshine startup",
            &desktop_command(&config, &edid, "replace-start", 215),
            Duration::from_secs(230),
        )
        .await?;
    install.artifact("runtime-sources", runtime).await?;
    install.step(
        "NOLAND_DEFAULT_APPS_V1", "started", "Docker default apps",
        &format!("timeout --kill-after=5s 1500s python3 -I -B - \"$1\" <<'NOLAND_DEFAULT_APPS_PY'\n{INSTALL_DEFAULT_APPS}\nNOLAND_DEFAULT_APPS_PY"),
        Duration::from_secs(1530),
    ).await
}

struct Install<'a> {
    context: &'a AppContext,
    state: &'a PersistedAppState,
    connection: &'a Connection,
    instance_id: u64,
}

impl Install<'_> {
    async fn exec(&self, command: &str, input: Vec<u8>, limit: Duration) -> AppResult<ExecOutput> {
        docker_play::check_account(self.context, self.state).await?;
        let output = self
            .connection
            .exec_pinned(command, Some(input), limit, 4096)
            .await
            .map_err(|error| match error {
                noland_ssh::Error::Timeout => AppError::Timeout(
                    "Docker setup exceeded its deadline; resume to recheck the installed artifacts"
                        .into(),
                ),
                _ => failure("Pinned SSH to the Docker rental failed"),
            })?;
        docker_play::check_account(self.context, self.state).await?;
        if output.status_code != 0 {
            return Err(failure("The pinned Docker setup command did not complete"));
        }
        Ok(output)
    }

    async fn step(
        &self,
        marker: &str,
        expected: &str,
        stage: &str,
        script: &str,
        limit: Duration,
    ) -> AppResult<()> {
        tracing::info!(
            instance_id = self.instance_id,
            stage,
            "Preparing Docker rental"
        );
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let script = format!(
            r#"
            if {{ [ ! -f /.dockerenv ] && [ ! -f /run/.containerenv ]; }} ||
               {{ [ -n "${{CONTAINER_ID:-}}" ] && [ "$CONTAINER_ID" != "$2" ]; }}; then
                exit 1
            fi
            export NOLAND_INSTANCE_ID="$2"
            {script}
        "#
        );
        let command = format!(
            "sh -c {} noland-stage {nonce} {}",
            quote(&script),
            self.instance_id
        );
        let output = self.exec(&command, vec![], limit).await?;
        if report(&output.stdout, marker, &nonce) != Some(expected) {
            return Err(failure(&format!(
                "{stage} did not report readiness; resume to revalidate the rental"
            )));
        }
        Ok(())
    }

    async fn artifact(&self, kind: &str, bytes: Vec<u8>) -> AppResult<()> {
        tracing::info!(
            instance_id = self.instance_id,
            kind,
            "Verifying Docker rental artifact"
        );
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let digest = Sha256::digest(&bytes);
        let args = format!(
            "{nonce} {} {kind} {} {digest:x}",
            self.instance_id,
            bytes.len()
        );
        let line = |script: &str, action| {
            format!("sh -c {} noland-install {args} {action}", quote(script))
        };
        let status = |output: &ExecOutput, expected| {
            report(&output.stdout, "NOLAND_DOCKER_INSTALL_V1", &nonce) == Some(expected)
        };
        let remote = self
            .exec(
                &line(INSTALL_ARTIFACT, "check"),
                vec![],
                Duration::from_secs(30),
            )
            .await?;
        if status(&remote, "current") {
            return Ok(());
        }
        if !status(&remote, "needs_install") {
            return Err(failure(
                "Docker artifact precheck did not confirm the installation scope",
            ));
        }
        let uploaded = self
            .exec(
                &line(INSTALL_ARTIFACT, "upload"),
                bytes,
                Duration::from_secs(330),
            )
            .await?;
        if !status(&uploaded, "uploaded") {
            return Err(failure(&format!(
                "Verified Docker {kind} upload did not complete"
            )));
        }
        let (script, seconds) = match kind {
            "state-agent" => (format!("install_state_agent() {{\npython3 -I - \"$@\" <<'NOLAND_STORAGE_INSTALLER'\n{INSTALL_STORAGE}\nNOLAND_STORAGE_INSTALLER\n}}\n{INSTALL_ARTIFACT}"), 300),
            "runtime-sources" => (INSTALL_ARTIFACT.to_owned(), 2730),
            _ => (INSTALL_ARTIFACT.to_owned(), 300),
        };
        let installed = self
            .exec(
                &line(&script, "install"),
                vec![],
                Duration::from_secs(seconds),
            )
            .await?;
        if !status(&installed, "installed") {
            return Err(failure(&format!(
                "Verified Docker {kind} installation did not complete"
            )));
        }
        Ok(())
    }
}

fn artifact(name: &str) -> AppResult<&'static [u8]> {
    let (_, bytes, pin) = ARTIFACTS
        .iter()
        .find(|(entry, _, _)| *entry == name)
        .ok_or_else(|| {
            failure("This app build does not contain the Linux Docker provisioning bundle")
        })?;
    if format!("{:x}", Sha256::digest(bytes)) != *pin {
        return Err(failure(
            "The bundled Docker artifact failed checksum verification",
        ));
    }
    Ok(bytes)
}

fn state_agent() -> AppResult<Vec<u8>> {
    let dir = super::shared_storage::agent_runtime::locate_state_agent_source_dir()?
        .join("prebuilt/x86_64");
    let path = dir.join("noland-state-agent");
    let checksums = std::fs::read_to_string(dir.join("SHA256SUMS"))?;
    let expected = checksums.lines().find_map(|line| {
        let (digest, name) = line.split_once("  ")?;
        (Path::new(name) == Path::new("noland-state-agent")).then_some(digest)
    });
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_ARTIFACT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.is_empty()
        || bytes.len() > MAX_ARTIFACT
        || expected != Some(format!("{:x}", Sha256::digest(&bytes)).as_str())
    {
        return Err(failure(
            "The Linux x86-64 Shared Storage agent failed bundle verification",
        ));
    }
    Ok(bytes)
}

fn runtime_bundle(companion: &[u8], audit: &[u8]) -> AppResult<Vec<u8>> {
    let files: [(&str, &[u8]); 5] = [
        (
            "scripts/runtime/install-container-runtime.sh",
            include_bytes!("../../../scripts/runtime/install-container-runtime.sh"),
        ),
        (
            "scripts/runtime/proot-storage-journal.patch",
            include_bytes!("../../../scripts/runtime/proot-storage-journal.patch"),
        ),
        (
            "streaming-images/vast-docker/startup-sunshine-x11.py",
            START_SUNSHINE.as_bytes(),
        ),
        ("prebuilt/noland-runtime", companion),
        ("prebuilt/proot-audit", audit),
    ];
    let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    for (path, bytes) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        archive.append_data(&mut header, path, bytes)?;
    }
    Ok(archive.into_inner()?.finish()?)
}

fn require_supported_architecture(report: &str) -> AppResult<()> {
    if let ["x86_64", "amd64", "glibc", version] = report
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .as_slice()
    {
        if version.split_once('.').is_some_and(|(major, minor)| {
            matches!((major.parse::<u32>(), minor.parse::<u32>()), (Ok(major), Ok(minor)) if (major, minor) >= (2, 39))
        }) {
            return Ok(());
        }
    }
    Err(failure(
        "Docker provisioning requires the qualified Linux x86-64 image with glibc 2.39 or newer",
    ))
}

fn report<'a>(output: &'a str, marker: &str, nonce: &str) -> Option<&'a str> {
    let prefix = format!("{marker} {nonce} ");
    let mut rows = output.lines().filter_map(|line| line.strip_prefix(&prefix));
    rows.next().filter(|_| rows.next().is_none())
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn desktop_command(config: &str, edid: &str, phase: &str, seconds: u64) -> String {
    format!("timeout --kill-after=3s {seconds}s python3 -I -B - \"$1\" '{config}' {phase} '{edid}' <<'NOLAND_STARTUP_PY'\n{START_SUNSHINE}\nNOLAND_STARTUP_PY")
}

fn failure(message: &str) -> AppError {
    AppError::Provisioning(message.into())
}
