use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::Path;

use toml_spanner::{Arena, Item, Table};

use crate::{Download, Hardware};

const DEFAULT_MODELS: &str = include_str!("../../../config/models.toml");
const MAX_CONFIG: u64 = 256 * 1024;

/// Perfil explícito. Reasoning não é fallback implícito.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// Autocomplete ou pergunta curta.
    Fast,
    /// Código e ferramentas.
    Coder,
    /// Planejamento sob demanda.
    Reasoning,
}

/// Uma rota OpenAI-compatible. Não contém segredo nem pesos em memória.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Model {
    /// Chave curta, única no registro.
    pub id: String,
    /// Identificador que o daemon ou provedor espera.
    pub model: String,
    /// URL base antes de /chat/completions.
    pub base_url: String,
    /// Apenas o nome da variável de ambiente.
    pub key_env: Option<String>,
    /// Local exige endereço de loopback.
    pub local: bool,
    /// Orçamento de contexto em tokens.
    pub context: u32,
    /// Perfil de uso.
    pub profile: Profile,
    /// O template e o provedor anunciam suporte a chamadas estruturadas.
    pub tools: bool,
    /// Peso opt-in. Nenhum download é disparado pelo registro.
    pub download: Option<Download>,
}

/// Configuração validada, carregada apenas ao abrir Agents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registry {
    /// Rotas em ordem de preferência.
    pub models: Vec<Model>,
    /// Somente o espaço dos pesos privados do Koda.
    pub max_disk_bytes: u64,
}

impl Default for Registry {
    fn default() -> Self {
        Self::parse(DEFAULT_MODELS).expect("shipped config/models.toml must be valid")
    }
}

impl Registry {
    /// Somente um arquivo ausente recebe os padrões. Nunca lê configuração do projeto.
    pub fn load(path: &Path) -> Result<Self, String> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("models.toml: {e}")),
        };
        let mut source = String::new();
        file.take(MAX_CONFIG + 1)
            .read_to_string(&mut source)
            .map_err(|e| e.to_string())?;
        Self::parse(&source)
    }

    /// Impede configurações parciais de mudarem o destino silenciosamente.
    pub fn parse(source: &str) -> Result<Self, String> {
        if source.len() as u64 > MAX_CONFIG {
            return Err("models.toml exceeds 256 KiB".into());
        }
        let arena = Arena::new();
        let doc = toml_spanner::parse_recoverable(source, &arena);
        if !doc.errors().is_empty() {
            return Err("Invalid models.toml syntax".into());
        }
        let root = doc.table();
        check_keys(root, &["max_disk_bytes", "models"])?;
        let max_disk_bytes = root
            .get("max_disk_bytes")
            .and_then(Item::as_u64)
            .ok_or("Invalid max_disk_bytes")?;
        let items = root
            .get("models")
            .and_then(Item::as_table)
            .ok_or("Missing [models]")?;
        let mut models = Vec::new();
        for (key, item) in items {
            if models.len() >= 128 || !identifier(key.name, 48) {
                return Err("Invalid model id or too many models".into());
            }
            let params = item.as_table().ok_or("Expected [models.<id>]")?;
            models.push(Model::parse(key.name, params).map_err(|e| format!("{}: {e}", key.name))?);
        }
        if models.is_empty() {
            return Err("At least one model is required".into());
        }
        Ok(Self {
            models,
            max_disk_bytes,
        })
    }

    /// Escolhe pelo perfil e fronteira de confiança, sem trocar local por nuvem.
    /// Prioriza credenciais disponíveis na nuvem sem armazenar os seus valores.
    pub fn route(&self, profile: Profile, local: bool, hardware: &Hardware) -> Option<&Model> {
        self.select(profile, local, hardware, false)
    }

    /// Edição e execução exigem suporte declarado a ferramentas estruturadas.
    pub fn route_tools(&self, local: bool, hardware: &Hardware) -> Option<&Model> {
        self.select(Profile::Coder, local, hardware, true)
    }

    fn select(
        &self,
        profile: Profile,
        local: bool,
        hardware: &Hardware,
        tools: bool,
    ) -> Option<&Model> {
        self.models
            .iter()
            .filter(|m| m.local == local && m.profile == profile && (!tools || m.tools))
            .filter(|m| !local || m.fits(hardware))
            .min_by_key(|m| {
                m.key_env
                    .as_deref()
                    .is_some_and(|key| std::env::var_os(key).is_none_or(|v| v.is_empty()))
            })
    }
}

impl Model {
    fn parse(id: &str, t: &Table<'_>) -> Result<Self, String> {
        const DOWNLOAD: [&str; 4] = [
            "download_url",
            "download_name",
            "download_bytes",
            "download_sha256",
        ];
        check_keys(
            t,
            &[
                "model",
                "base_url",
                "local",
                "key_env",
                "context",
                "profile",
                "tools",
                "download_url",
                "download_name",
                "download_bytes",
                "download_sha256",
            ],
        )?;
        let string = |k| {
            t.get(k)
                .and_then(Item::as_str)
                .filter(|v| !v.is_empty() && v.len() <= 1024 && !v.chars().any(char::is_control))
                .map(str::to_owned)
                .ok_or_else(|| format!("Invalid {k}"))
        };
        let flag = |k| {
            t.get(k)
                .and_then(Item::as_bool)
                .ok_or_else(|| format!("Invalid {k}"))
        };
        let local = flag("local")?;
        let model = string("model")?;
        let base_url = string("base_url")?.trim_end_matches('/').to_owned();
        let url = reqwest::Url::parse(&base_url).map_err(|_| "Invalid base_url")?;
        let host = url.host_str().ok_or("No hostname")?;
        let loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]");
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.path().ends_with("/v1")
            || local != loopback
            || !(url.scheme() == "https" || local && url.scheme() == "http")
            || base_url.contains(['@', '\\'])
            || base_url.chars().any(char::is_whitespace)
        {
            return Err("Use a local loopback URL or an HTTPS API ending in /v1".into());
        }
        let key_env = if local {
            if t.get("key_env").is_some() {
                return Err("Local models must not receive credentials".into());
            }
            None
        } else {
            let k = string("key_env")?;
            if k.len() > 128
                || k.as_bytes()[0].is_ascii_digit()
                || !k
                    .bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
            {
                return Err("Expected an environment variable name".into());
            }
            Some(k)
        };
        let profile = match string("profile")?.as_str() {
            "fast" => Profile::Fast,
            "coder" => Profile::Coder,
            "reasoning" => Profile::Reasoning,
            _ => return Err("Expected fast, coder or reasoning".into()),
        };
        let context = t
            .get("context")
            .and_then(Item::as_u64)
            .filter(|v| (512..=16_777_216).contains(v))
            .ok_or("Invalid context")? as u32;
        let download = if DOWNLOAD.iter().any(|k| t.get(k).is_some()) {
            if !local {
                return Err("Downloads are for local models only".into());
            }
            let d = Download {
                name: string("download_name")?,
                url: string("download_url")?,
                bytes: t
                    .get("download_bytes")
                    .and_then(Item::as_u64)
                    .ok_or("Missing size")?,
                sha256: string("download_sha256")?.to_ascii_lowercase(),
            };
            d.validate()?;
            Some(d)
        } else {
            None
        };
        Ok(Self {
            id: id.into(),
            model,
            base_url,
            key_env,
            local,
            profile,
            context,
            tools: flag("tools")?,
            download,
        })
    }

    /// Estimativa para pesos de 4 bits com folga. Aliases sem tamanho ficam a cargo do daemon.
    pub fn fits(&self, hw: &Hardware) -> bool {
        let Some(free) = hw.capacity() else {
            return true;
        };
        if let Some(d) = &self.download {
            return free >= d.bytes.saturating_add((d.bytes / 3).max(768 << 20));
        }
        let mut need = 0;
        for component in self.model.split([':', '-', '/']) {
            let Some(n) = component
                .strip_suffix(['b', 'B'])
                .and_then(|v| v.parse::<f64>().ok())
            else {
                continue;
            };
            if n.is_finite() && n > 0.0 {
                need = need.max(((0.8 * n + 0.8).ceil() * (1_u64 << 30) as f64) as u64);
            }
        }
        free >= need
    }
}

fn check_keys(t: &Table<'_>, allowed: &[&str]) -> Result<(), String> {
    for (k, _) in t {
        if !allowed.contains(&k.name) {
            return Err("Unknown key in models.toml".into());
        }
    }
    Ok(())
}

fn identifier(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_do_not_fallback_to_cloud_or_reasoning() {
        let mut r = Registry::default();
        let hw = Hardware {
            ram_available: Some(3 << 30),
            ..Default::default()
        };
        assert_eq!(
            r.route(Profile::Fast, true, &hw).unwrap().model,
            "qwen2.5-coder:1.5b"
        );
        assert!(r.route(Profile::Reasoning, true, &hw).is_none());
        assert!(r.route_tools(true, &hw).is_none());
        assert!(
            r.route_tools(true, &Hardware::default())
                .is_some_and(|m| m.tools)
        );
        assert!(!r.route(Profile::Fast, false, &hw).unwrap().local);
        r.models.retain(|m| !m.local);
        assert!(r.route(Profile::Fast, true, &hw).is_none());
    }

    #[test]
    fn invalid_routes_are_not_silently_accepted() {
        for bad in [
            DEFAULT_MODELS.replace("127.0.0.1", "evil.example"),
            DEFAULT_MODELS.replace("https://openrouter.ai", "http://openrouter.ai"),
            DEFAULT_MODELS.replace("https://openrouter.ai", "https://token@openrouter.ai"),
            DEFAULT_MODELS.replace("OPENROUTER_API_KEY", "sk-fake"),
            DEFAULT_MODELS.replacen("local = true", "local = true\ndownload_bytes = 50", 1),
            DEFAULT_MODELS.replacen("local = true", "local = true\nkey_env = 'TEST'", 1),
            DEFAULT_MODELS.replacen("local = true", "local = true\napi_key = 'fake'", 1),
        ] {
            assert!(Registry::parse(&bad).is_err());
        }
    }
}
