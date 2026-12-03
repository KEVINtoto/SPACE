use std::{error::Error, fs, path::Path};

use agent_sandbox_protocol::{RunBrowserInput, RunCodeInput, RunComputerInput, ToolCallResponse};
use schemars::{generate::SchemaSettings, schema_for};

fn main() -> Result<(), Box<dyn Error>> {
    let check = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => false,
        [arg] if arg == "--check" => true,
        _ => return Err("usage: export-schemas [--check]".into()),
    };
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas");
    if !check {
        fs::create_dir_all(&directory)?;
    }
    let schemas = [
        ("run_code.schema.json", schema_for!(RunCodeInput)),
        ("run_browser.schema.json", schema_for!(RunBrowserInput)),
        ("run_computer.schema.json", schema_for!(RunComputerInput)),
        (
            "tool_result.schema.json",
            SchemaSettings::draft2020_12()
                .for_serialize()
                .into_generator()
                .into_root_schema_for::<ToolCallResponse>(),
        ),
    ];
    let mut stale = Vec::new();
    for (name, schema) in schemas {
        let path = directory.join(name);
        let content = serde_json::to_string_pretty(&schema)? + "\n";
        if check {
            if fs::read_to_string(&path).as_deref().ok() != Some(content.as_str()) {
                stale.push(name);
            }
        } else {
            fs::write(path, content)?;
        }
    }
    if !stale.is_empty() {
        return Err(format!(
            "regenerate schemas with export-schemas ({})",
            stale.join(", ")
        )
        .into());
    }
    Ok(())
}
