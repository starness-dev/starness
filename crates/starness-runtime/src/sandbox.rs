//! Fail-closed execution sandbox policy for `@starness/exec`.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use secrecy::{ExposeSecret, SecretString};

/// Execution isolation policy applied to `@starness/exec` commands.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ExecSandbox {
    /// Run commands directly on the local host (default).
    #[default]
    Local,
    /// Execute commands inside an existing Docker container via `docker exec`.
    /// Fails closed if `container` is empty or whitespace.
    Docker {
        container: String,
        workdir: Option<String>,
    },
    /// Execute commands on the local host while constraining `cwd` strictly inside `root`.
    /// Fails closed if the resolved canonical `cwd` escapes `root` via `..` or symlinks.
    WorkspaceScoped { root: PathBuf },
}

/// Prepared program, arguments, cwd, and host-side env vars ready to spawn.
#[derive(Debug, Clone)]
pub struct PreparedCommand {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub host_env: Vec<(String, SecretString)>,
}

impl ExecSandbox {
    /// Parses CLI `--sandbox` syntax: `local`, `docker:<container>`, or `workspace:<dir>`.
    pub fn parse_str(raw: &str) -> anyhow::Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("local") {
            return Ok(Self::Local);
        }
        if let Some(container) = trimmed.strip_prefix("docker:") {
            let container = container.trim();
            if container.is_empty() {
                bail!("invalid sandbox `{raw}`: docker container id/name must be non-empty");
            }
            return Ok(Self::Docker {
                container: container.to_owned(),
                workdir: None,
            });
        }
        if let Some(dir) = trimmed.strip_prefix("workspace:") {
            let dir = dir.trim();
            if dir.is_empty() {
                bail!("invalid sandbox `{raw}`: workspace root directory must be non-empty");
            }
            return Ok(Self::WorkspaceScoped {
                root: PathBuf::from(dir),
            });
        }
        bail!(
            "invalid sandbox `{raw}` (expected `local`, `docker:<container>`, or `workspace:<dir>`)"
        );
    }

    /// Validates sandbox configuration fail-closed before spawning.
    pub fn validate(&self) -> anyhow::Result<()> {
        match self {
            Self::Local => Ok(()),
            Self::Docker { container, .. } => {
                if container.trim().is_empty() {
                    bail!("docker sandbox failed closed: container id/name must be non-empty");
                }
                Ok(())
            }
            Self::WorkspaceScoped { root } => {
                if root.as_os_str().is_empty() {
                    bail!("workspace sandbox failed closed: root directory must be non-empty");
                }
                Ok(())
            }
        }
    }

    /// Translates an `@starness/exec` command request into a concrete [`PreparedCommand`]
    /// under this sandbox policy. Never falls back to unsandboxed host execution on error.
    pub fn prepare_command(
        &self,
        program: &str,
        args: &[String],
        cwd: Option<&str>,
        env: &[(String, SecretString)],
        has_stdin: bool,
    ) -> anyhow::Result<PreparedCommand> {
        self.validate()?;
        match self {
            Self::Local => Ok(PreparedCommand {
                program: program.to_owned(),
                args: args.to_vec(),
                cwd: cwd.map(PathBuf::from),
                host_env: env.to_vec(),
            }),
            Self::Docker { container, workdir } => {
                let container = container.trim();
                let mut docker_args = vec!["exec".to_owned()];
                if has_stdin {
                    docker_args.push("-i".to_owned());
                }
                if let Some(dir) = cwd.or(workdir.as_deref())
                    && !dir.is_empty()
                {
                    docker_args.push("-w".to_owned());
                    docker_args.push(dir.to_owned());
                }
                for (k, val) in env {
                    docker_args.push("-e".to_owned());
                    docker_args.push(format!("{k}={}", val.expose_secret()));
                }
                docker_args.push(container.to_owned());
                docker_args.push(program.to_owned());
                docker_args.extend(args.iter().cloned());
                Ok(PreparedCommand {
                    program: "docker".to_owned(),
                    args: docker_args,
                    cwd: None,
                    host_env: Vec::new(),
                })
            }
            Self::WorkspaceScoped { root } => {
                let canonical_root = root.canonicalize().with_context(|| {
                    format!(
                        "workspace sandbox failed closed: cannot resolve root `{}`",
                        root.display()
                    )
                })?;
                let candidate = match cwd {
                    None | Some("") => canonical_root.clone(),
                    Some(dir) => {
                        let p = Path::new(dir);
                        if p.is_absolute() {
                            p.to_path_buf()
                        } else {
                            canonical_root.join(p)
                        }
                    }
                };
                let canonical_cwd = candidate.canonicalize().with_context(|| {
                    format!(
                        "workspace sandbox failed closed: cannot resolve cwd `{}` inside root `{}`",
                        candidate.display(),
                        canonical_root.display()
                    )
                })?;
                if !canonical_cwd.starts_with(&canonical_root) {
                    bail!(
                        "workspace sandbox failed closed: cwd `{}` escapes root `{}`",
                        canonical_cwd.display(),
                        canonical_root.display()
                    );
                }
                Ok(PreparedCommand {
                    program: program.to_owned(),
                    args: args.to_vec(),
                    cwd: Some(canonical_cwd),
                    host_env: env.to_vec(),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_str_accepts_valid_specs_and_rejects_invalid_or_empty() {
        assert_eq!(ExecSandbox::parse_str("local").unwrap(), ExecSandbox::Local);
        assert_eq!(
            ExecSandbox::parse_str("docker:my-box").unwrap(),
            ExecSandbox::Docker {
                container: "my-box".to_owned(),
                workdir: None,
            }
        );
        assert_eq!(
            ExecSandbox::parse_str("workspace:/tmp/ws").unwrap(),
            ExecSandbox::WorkspaceScoped {
                root: PathBuf::from("/tmp/ws"),
            }
        );
        assert!(ExecSandbox::parse_str("docker:").is_err());
        assert!(ExecSandbox::parse_str("docker:   ").is_err());
        assert!(ExecSandbox::parse_str("workspace:").is_err());
        assert!(ExecSandbox::parse_str("bubblewrap:/tmp").is_err());
    }

    #[test]
    fn docker_sandbox_fails_closed_and_builds_exact_argv() {
        let empty = ExecSandbox::Docker {
            container: "   ".to_owned(),
            workdir: None,
        };
        assert!(empty.prepare_command("echo", &["hi".into()], None, &[], false).is_err());

        let box_sb = ExecSandbox::Docker {
            container: "runner-1".to_owned(),
            workdir: Some("/app".to_owned()),
        };
        let env = vec![("TOKEN".to_owned(), SecretString::from("s3cr3t"))];
        let prepared = box_sb
            .prepare_command("ls", &["-la".into()], None, &env, true)
            .unwrap();
        assert_eq!(prepared.program, "docker");
        assert_eq!(
            prepared.args,
            vec!["exec", "-i", "-w", "/app", "-e", "TOKEN=s3cr3t", "runner-1", "ls", "-la"]
        );
        assert!(prepared.cwd.is_none());
        assert!(prepared.host_env.is_empty());
    }

    #[test]
    fn workspace_sandbox_allows_subpaths_and_rejects_escapes() {
        let base = std::env::temp_dir().join(format!(
            "starness_ws_sb_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let sub = base.join("sub");
        let outside = base.parent().unwrap().join(format!(
            "starness_ws_out_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let sb = ExecSandbox::WorkspaceScoped { root: base.clone() };
        let ok = sb
            .prepare_command("echo", &["ok".into()], Some("sub"), &[], false)
            .unwrap();
        assert_eq!(ok.cwd.unwrap(), sub.canonicalize().unwrap());

        let escape_rel = format!("../{}", outside.file_name().unwrap().to_string_lossy());
        let err_rel = sb
            .prepare_command("echo", &["no".into()], Some(&escape_rel), &[], false)
            .unwrap_err();
        assert!(err_rel.to_string().contains("escapes root"), "{err_rel}");

        let err_abs = sb
            .prepare_command(
                "echo",
                &["no".into()],
                Some(&outside.to_string_lossy()),
                &[],
                false,
            )
            .unwrap_err();
        assert!(err_abs.to_string().contains("escapes root"), "{err_abs}");

        #[cfg(unix)]
        {
            let link = base.join("escape_link");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let err_link = sb
                .prepare_command("echo", &["no".into()], Some("escape_link"), &[], false)
                .unwrap_err();
            assert!(err_link.to_string().contains("escapes root"), "{err_link}");
        }

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
