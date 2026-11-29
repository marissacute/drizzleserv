use std::ffi::OsString;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use anyhow::Context as _;

pub const DEFAULT_CONFIG_PATH: &str = "/etc/drizzleserv/config.yaml";

pub struct Args {
    pub config: PathBuf,
    pub check: bool,
}

impl Args {
    pub fn parse(mut args: impl Iterator<Item = OsString>) -> anyhow::Result<Self> {
        let mut config = PathBuf::from(DEFAULT_CONFIG_PATH);
        let mut check = false;

        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--config") => {
                    config = args.next().with_context(|| "--config needs a path")?.into();
                }
                Some("--check") => check = true,
                _ => anyhow::bail!(
                    "unknown argument {arg:?}; usage: drizzleserv [--config <path>] [--check]"
                ),
            }
        }

        Ok(Self { config, check })
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: Server,
    pub content: Content,
    #[serde(default)]
    pub markdown: Markdown,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub bind: IpAddr,
    pub port: u16,
    #[serde(default)]
    pub domains: Vec<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Content {
    pub root: PathBuf,
    pub index: Vec<String>,
    #[serde(default)]
    pub case_insensitive: bool,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Markdown {
    #[serde(default)]
    pub template: Option<PathBuf>,
    pub max_file_mb: u64,
}

impl Default for Markdown {
    fn default() -> Self {
        Self {
            template: None,
            max_file_mb: 8,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let config = Self::parse(&text)
            .with_context(|| format!("failed to parse config {}", path.display()))?;
        config.check()?;
        Ok(config)
    }

    fn parse(text: &str) -> anyhow::Result<Self> {
        Ok(serde_saphyr::from_str(text)?)
    }

    fn check(&self) -> anyhow::Result<()> {
        let root = &self.content.root;
        let metadata = std::fs::metadata(root)
            .with_context(|| format!("cannot access content.root {}", root.display()))?;
        if !metadata.is_dir() {
            anyhow::bail!("content.root {} is not a directory", root.display());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = "\
server:
  bind: \"127.0.0.1\"
  port: 8080
content:
  root: /tmp
  index: [index.md, index.html]
";

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_valid_config() {
        let config = Config::parse(VALID).unwrap();
        assert_eq!(config.server.bind.to_string(), "127.0.0.1");
        assert_eq!(config.server.port, 8080);
        assert!(config.server.domains.is_empty());
        assert_eq!(config.content.root, PathBuf::from("/tmp"));
        assert_eq!(config.content.index, ["index.md", "index.html"]);
        assert!(!config.content.case_insensitive);
        assert!(config.markdown.template.is_none());
        assert_eq!(config.markdown.max_file_mb, 8);
    }

    #[test]
    fn parses_template_path() {
        let yaml = format!("{VALID}markdown:\n  template: /srv/template.html\n");
        let config = Config::parse(&yaml).unwrap();
        assert_eq!(
            config.markdown.template,
            Some(PathBuf::from("/srv/template.html"))
        );
    }

    #[test]
    fn parses_domains() {
        let yaml = VALID.replace(
            "  port: 8080",
            "  port: 8080\n  domains: [example.com, www.example.com]",
        );
        let config = Config::parse(&yaml).unwrap();
        assert_eq!(config.server.domains, ["example.com", "www.example.com"]);
    }

    #[test]
    fn parses_case_insensitive_flag() {
        let yaml = VALID.replace(
            "  index: [index.md, index.html]",
            "  index: [index.md, index.html]\n  case_insensitive: true",
        );
        assert!(Config::parse(&yaml).unwrap().content.case_insensitive);
    }

    #[test]
    fn parses_markdown_limit() {
        let yaml = format!("{VALID}markdown:\n  max_file_mb: 2\n");
        let config = Config::parse(&yaml).unwrap();
        assert_eq!(config.markdown.max_file_mb, 2);
    }

    #[test]
    fn accepts_comments() {
        let yaml = "\
server:
  bind: \"0.0.0.0\"  # address to listen on
  port: 80
content:
  root: /var/www/md
  index: [index.md]  # tried in order
";
        assert!(Config::parse(yaml).is_ok());
    }

    #[test]
    fn rejects_unknown_key() {
        let yaml = VALID.replace("port: 8080", "port: 8080\n  prot: 1");
        let error = Config::parse(&yaml).unwrap_err();
        assert!(error.to_string().contains("prot"), "{error}");

        let yaml = format!("{VALID}extra: 1\n");
        let error = Config::parse(&yaml).unwrap_err();
        assert!(error.to_string().contains("extra"), "{error}");

        let yaml = format!("{VALID}markdown:\n  max_file_m: 2\n");
        let error = Config::parse(&yaml).unwrap_err();
        assert!(error.to_string().contains("max_file_m"), "{error}");
    }

    #[test]
    fn rejects_bad_values() {
        let yaml = VALID.replace("port: 8080", "port: eighty");
        assert!(Config::parse(&yaml).is_err());

        let yaml = VALID.replace("bind: \"127.0.0.1\"", "bind: \"127.0.0.1.1\"");
        assert!(Config::parse(&yaml).is_err());
    }

    #[test]
    fn rejects_missing_root() {
        let yaml = VALID.replace("root: /tmp", "root: /definitely/not/here");
        let config = Config::parse(&yaml).unwrap();
        let error = config.check().unwrap_err();
        assert!(error.to_string().contains("content.root"), "{error}");
    }

    #[test]
    fn rejects_root_that_is_a_file() {
        let mut config = Config::parse(VALID).unwrap();
        config.content.root = std::env::current_exe().unwrap();
        assert!(config.check().is_err());
    }

    #[test]
    fn parses_args() {
        let parsed =
            Args::parse(args(&["--config", "/tmp/x.yaml", "--check"]).into_iter()).unwrap();
        assert_eq!(parsed.config, PathBuf::from("/tmp/x.yaml"));
        assert!(parsed.check);

        let parsed = Args::parse(args(&[]).into_iter()).unwrap();
        assert_eq!(parsed.config, PathBuf::from(DEFAULT_CONFIG_PATH));
        assert!(!parsed.check);
    }

    #[test]
    fn rejects_bad_args() {
        assert!(Args::parse(args(&["--nope"]).into_iter()).is_err());
        assert!(Args::parse(args(&["--config"]).into_iter()).is_err());
    }
}
