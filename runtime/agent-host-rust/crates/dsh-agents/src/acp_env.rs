use crate::{ChannelError, drivers::Spec, files::save, s};
use serde_json::{Value, json};
use std::path::Path;
const OPENAI: &str = "https://api.openai.com/v1";
const ANTHROPIC: &str = "https://api.anthropic.com";
const GEMINI: &str = "https://generativelanguage.googleapis.com/v1beta";

fn endpoint<'a>(c: &'a Value, k: &str, default: &'a str) -> &'a str {
    c["endpoints"][k]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(default)
}
fn opencode(root: &Path, c: &Value, model: Option<&str>) -> std::io::Result<std::path::PathBuf> {
    let (npm, url) = if c["endpoints"].get("openai").is_some() {
        (
            "openai-compatible",
            endpoint(c, "openai", OPENAI).to_owned(),
        )
    } else if c["endpoints"].get("anthropic").is_some() {
        let base = endpoint(c, "anthropic", ANTHROPIC);
        ("anthropic", format!("{}/v1", base.trim_end_matches("/v1")))
    } else if c["endpoints"].get("gemini").is_some() {
        ("google", endpoint(c, "gemini", GEMINI).into())
    } else {
        ("openai-compatible", endpoint(c, "responses", OPENAI).into())
    };
    let id = format!("dsh-go-{}", s(c, "id"));
    let mut options = json!({"baseURL":url,"apiKey":"{env:DSH_GO_OPENCODE_API_KEY}"});
    if c["headers"].is_object() {
        options["headers"] = c["headers"].clone()
    }
    let mut models = json!({});
    for name in c["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .chain(model)
    {
        models[name] = json!({"name":name})
    }
    let mut config = json!({"$schema":"https://opencode.ai/config.json","provider":{(id.clone()):{"npm":format!("@ai-sdk/{npm}"),"name":c["name"],"options":options,"models":models}}});
    if let Some(m) = model {
        config["model"] = format!("{id}/{m}").into()
    }
    let dir = root.join("channel-homes/opencode");
    std::fs::create_dir_all(&dir)?;
    let file = dir.join("opencode.json");
    save(&file, config.to_string().as_bytes())?;
    Ok(file)
}
pub fn apply(spec: &mut Spec, root: &Path, c: &Value, key: &str) -> Result<(), ChannelError> {
    if c["transport"] == "gateway" || key.is_empty() {
        return Ok(());
    }
    let model = c["modelSlots"]["default"]
        .as_str()
        .filter(|m| !m.is_empty())
        .or_else(|| c["models"][0].as_str());
    let env = &mut spec.environment;
    let extra = |env: &mut crate::cli_env::Environment| {
        if let Some(fields) = c["extraEnv"].as_object() {
            for (k, v) in fields {
                if let Some(v) = v.as_str() {
                    env.insert(k.clone(), v.into());
                }
            }
        }
    };
    extra(env);
    match spec.backend.as_str() {
        "acp:agy" | "acp:gemini" => {
            env.insert("GEMINI_API_KEY".into(), key.into());
            if let Some(url) = c["endpoints"]["gemini"].as_str().filter(|u| !u.is_empty()) {
                env.insert("GOOGLE_GEMINI_BASE_URL".into(), url.into());
            }
            if spec.backend == "acp:gemini" {
                let home = root.join("channel-homes/gemini");
                std::fs::create_dir_all(home.join(".gemini"))?;
                save(
                    &home.join(".gemini/settings.json"),
                    br#"{"security":{"auth":{"selectedType":"gemini-api-key"}}}"#,
                )?;
                env.insert(
                    "GEMINI_CLI_HOME".into(),
                    home.to_string_lossy().into_owned(),
                );
                if let Some(m) = model {
                    env.insert("GEMINI_MODEL".into(), m.into());
                }
            }
        }
        "acp:qwen" => {
            env.insert(
                "OPENAI_BASE_URL".into(),
                endpoint(c, "openai", OPENAI).into(),
            );
            env.insert("OPENAI_API_KEY".into(), key.into());
            if !spec.args.iter().any(|arg| arg == "--auth-type") {
                spec.args.extend(["--auth-type".into(), "openai".into()]);
            }
            if let Some(m) = model {
                env.insert("OPENAI_MODEL".into(), m.into());
                env.insert("QWEN_MODEL".into(), m.into());
                if !spec.args.iter().any(|arg| arg == "--model") {
                    spec.args.extend(["--model".into(), m.into()]);
                }
            }
        }
        "acp:opencode" => {
            env.insert(
                "OPENCODE_CONFIG".into(),
                opencode(root, c, model)?.to_string_lossy().into_owned(),
            );
            env.insert("DSH_GO_OPENCODE_API_KEY".into(), key.into());
        }
        id if id.starts_with("acp:custom-") => {
            for (protocol, base, auth, model_name, url) in [
                (
                    "openai",
                    "OPENAI_BASE_URL",
                    "OPENAI_API_KEY",
                    "OPENAI_MODEL",
                    endpoint(c, "responses", OPENAI),
                ),
                (
                    "anthropic",
                    "ANTHROPIC_BASE_URL",
                    if c["authHeader"] == "x-api-key" {
                        "ANTHROPIC_API_KEY"
                    } else {
                        "ANTHROPIC_AUTH_TOKEN"
                    },
                    "ANTHROPIC_MODEL",
                    ANTHROPIC,
                ),
                (
                    "gemini",
                    "GOOGLE_GEMINI_BASE_URL",
                    "GEMINI_API_KEY",
                    "GEMINI_MODEL",
                    GEMINI,
                ),
            ] {
                if c["endpoints"].get(protocol).is_some()
                    || protocol == "openai" && c["endpoints"].get("responses").is_some()
                {
                    env.insert(base.into(), endpoint(c, protocol, url).into());
                    env.insert(auth.into(), key.into());
                    if let Some(m) = model {
                        env.insert(model_name.into(), m.into());
                    }
                }
            }
            extra(env);
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qwen_channel_builds_acp_environment() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let mut spec = Spec {
            backend: "acp:qwen".into(),
            program: "qwen".into(),
            args: vec![],
            cwd: root.path().to_path_buf(),
            resume: None,
            mode: None,
            mcp: None,
            environment: crate::cli_env::Environment::new(),
        };
        apply(
            &mut spec,
            root.path(),
            &json!({
                "endpoints":{"openai":"https://api.example.invalid/v1"},
                "models":["fixture-model"],
                "extraEnv":{"FIXTURE_CHANNEL":"enabled"}
            }),
            "fixture-key",
        )?;
        assert_eq!(spec.environment["OPENAI_API_KEY"], "fixture-key");
        assert_eq!(
            spec.environment["OPENAI_BASE_URL"],
            "https://api.example.invalid/v1"
        );
        assert_eq!(spec.environment["QWEN_MODEL"], "fixture-model");
        assert_eq!(spec.environment["FIXTURE_CHANNEL"], "enabled");
        assert_eq!(
            spec.args,
            ["--auth-type", "openai", "--model", "fixture-model"]
        );
        Ok(())
    }
}
