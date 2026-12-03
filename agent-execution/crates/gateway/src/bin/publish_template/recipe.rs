use std::{fs::File, io::Read, path::Path};

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Result, TEMPLATE, archive};

const PARENT: &str = "agent-browser";
const BODY_LIMIT: usize = 2 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    metadata: Metadata,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    name: String,
    base: String,
    description: String,
    vcpu: u32,
    memory_mib: u32,
    disk_size_mb: u32,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum Step {
    Copy {
        name: Option<String>,
        #[serde(alias = "source_path")]
        source: String,
        dest: String,
    },
    Run {
        name: Option<String>,
        command: String,
        user: Option<String>,
    },
    SetRuntime {
        name: Option<String>,
        declaration: toml::Value,
    },
}

pub(super) fn request(
    path: &Path,
    base: &str,
    blob_sha256: &str,
    tags: Vec<String>,
) -> Result<String> {
    let parent = base.strip_prefix("agent-browser@").unwrap_or_default();
    if !valid_digest(parent) {
        return Err(
            "--base must be an immutable agent-browser@sha256: or agent-browser@blake3: reference"
                .into(),
        );
    }
    if !hex_digest(blob_sha256) {
        return Err("--blob-sha256 must be a 64-character lowercase SHA-256 digest".into());
    }
    let tags = tags
        .iter()
        .map(|tag| publish_tag(tag))
        .collect::<Result<Vec<_>>>()?;

    let mut source = String::new();
    File::open(path)?
        .take((BODY_LIMIT + 1) as u64)
        .read_to_string(&mut source)?;
    if source.len() > BODY_LIMIT {
        return Err("template recipe exceeds the Admin API body limit".into());
    }
    let Recipe { metadata, steps } = toml::from_str(&source)?;
    if metadata.name != TEMPLATE || metadata.base != PARENT {
        return Err("recipe metadata must name agent-sandbox and its agent-browser base".into());
    }
    if !matches!(&steps[..], [.., Step::SetRuntime { .. }]) {
        return Err("agent-sandbox recipe must end with a set-runtime step".into());
    }
    let steps = steps
        .into_iter()
        .map(|step| step.encode(blob_sha256))
        .collect::<Result<Vec<_>>>()?;
    let json = serde_json::to_string(&json!({
        "recipe": {
            "metadata": {"description": metadata.description},
            "build_config": {
                "vcpu": metadata.vcpu,
                "memory_bytes": u64::from(metadata.memory_mib) * MIB,
                "disk_bytes": u64::from(metadata.disk_size_mb) * MIB
            },
            "origin": {"from_template": {"base": base}},
            "steps": steps
        },
        "publish_tags": tags
    }))?;
    if json.len() > BODY_LIMIT {
        return Err("template build request exceeds the 2 MiB Admin API body limit".into());
    }
    Ok(json)
}

impl Step {
    fn encode(self, digest: &str) -> Result<Value> {
        let (display_name, mut wire) = match self {
            Step::Copy { name, source, dest } => {
                if !archive::has_source_path(&source) {
                    return Err(format!(
                        "copy source {source} is missing from the agent-sandbox archive"
                    )
                    .into());
                }
                (
                    name,
                    json!({"copy": {"blob_sha256": digest, "source_path": source, "dest": dest}}),
                )
            }
            Step::Run {
                name,
                command,
                user,
            } => (name, json!({"run": {"command": command, "user": user}})),
            Step::SetRuntime { name, declaration } => {
                if declaration
                    .get("schema_version")
                    .and_then(toml::Value::as_integer)
                    != Some(2)
                {
                    return Err("agent-sandbox requires template runtime schema 2".into());
                }
                (name, json!({"set_runtime": declaration}))
            }
        };
        if let Some(name) = display_name {
            wire["display_name"] = Value::String(name);
        }
        Ok(wire)
    }
}

pub(super) fn valid_digest(value: &str) -> bool {
    value
        .split_once(':')
        .is_some_and(|(kind, hex)| matches!(kind, "sha256" | "blake3") && hex_digest(hex))
}

fn hex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn publish_tag(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.len() <= 128
        && let Some((first, rest)) = value.as_bytes().split_first()
        && (first.is_ascii_alphanumeric() || *first == b'_')
        && rest
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    {
        return Ok(value);
    }
    Err("invalid --publish-tag".into())
}
