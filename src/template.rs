use std::fs::Metadata;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use anyhow::Context as _;

const DEFAULT_TEMPLATE: &str = include_str!("default.html");
const TITLE: &str = "{{title}}";
const CONTENT: &str = "{{content}}";

pub struct TemplateStore {
    path: Option<PathBuf>,
    loaded: Mutex<Loaded>,
}

struct Loaded {
    stamp: Option<Stamp>,
    template: Arc<Template>,
    missing: bool,
}

#[derive(PartialEq)]
struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl Stamp {
    fn of(metadata: &Metadata) -> Self {
        Self {
            modified: metadata.modified().ok(),
            len: metadata.len(),
        }
    }
}

impl TemplateStore {
    pub fn new(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let template = Arc::new(load(path.as_deref())?);
        let stamp = path
            .as_ref()
            .and_then(|path| std::fs::metadata(path).ok())
            .map(|metadata| Stamp::of(&metadata));
        Ok(Self {
            path,
            loaded: Mutex::new(Loaded {
                stamp,
                template,
                missing: false,
            }),
        })
    }

    pub fn current(&self) -> Arc<Template> {
        let Some(path) = &self.path else {
            return self.lock().template.clone();
        };

        // shortcut: mtime + length detect edits; a same-size edit within one
        // filesystem timestamp tick needs another change or a restart.
        let Ok(metadata) = std::fs::metadata(path) else {
            let mut loaded = self.lock();
            if !loaded.missing {
                loaded.missing = true;
                tracing::error!(
                    path = %path.display(),
                    "cannot read markdown template; keeping the previous version"
                );
            }
            return loaded.template.clone();
        };
        let stamp = Stamp::of(&metadata);

        let mut loaded = self.lock();
        if !loaded.missing && loaded.stamp.as_ref() == Some(&stamp) {
            return loaded.template.clone();
        }

        match std::fs::read_to_string(path)
            .map_err(anyhow::Error::from)
            .and_then(|source| Template::parse(&source))
        {
            Ok(template) => {
                loaded.template = Arc::new(template);
                loaded.stamp = Some(stamp);
                loaded.missing = false;
                tracing::info!(path = %path.display(), "reloaded markdown template");
            }
            Err(error) => {
                loaded.stamp = Some(stamp);
                loaded.missing = false;
                tracing::error!(
                    path = %path.display(),
                    %error,
                    "failed to reload markdown template; keeping the previous version"
                );
            }
        }
        loaded.template.clone()
    }

    fn lock(&self) -> MutexGuard<'_, Loaded> {
        self.loaded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub struct Template {
    prefix: String,
    middle: String,
    suffix: String,
    hash: u64,
}

impl Template {
    /// Splits a template around its single `{{title}}` and `{{content}}` placeholders.
    pub fn parse(source: &str) -> anyhow::Result<Self> {
        let Some(title) = source.find(TITLE) else {
            anyhow::bail!("markdown.template is missing {{{{title}}}}");
        };
        let Some(content) = source.find(CONTENT) else {
            anyhow::bail!("markdown.template is missing {{{{content}}}}");
        };
        anyhow::ensure!(
            source.matches(TITLE).count() == 1,
            "markdown.template must contain {{{{title}}}} exactly once"
        );
        anyhow::ensure!(
            source.matches(CONTENT).count() == 1,
            "markdown.template must contain {{{{content}}}} exactly once"
        );
        anyhow::ensure!(
            title < content,
            "markdown.template must place {{{{title}}}} before {{{{content}}}}"
        );

        let mut hasher = DefaultHasher::new();
        source.hash(&mut hasher);

        Ok(Self {
            prefix: source[..title].to_string(),
            middle: source[title + TITLE.len()..content].to_string(),
            suffix: source[content + CONTENT.len()..].to_string(),
            hash: hasher.finish(),
        })
    }

    /// Identifies this template's source, for cache keys and ETags.
    pub fn hash(&self) -> u64 {
        self.hash
    }

    #[cfg(test)]
    pub fn render(&self, title: &str, content: &str) -> String {
        self.render_with(title, content.len(), |page| page.push_str(content))
    }

    pub fn render_with(
        &self,
        title: &str,
        content_capacity: usize,
        write_content: impl FnOnce(&mut String),
    ) -> String {
        let capacity = self.prefix.len()
            + title.len()
            + self.middle.len()
            + content_capacity
            + self.suffix.len();
        let mut page = String::with_capacity(capacity);
        page.push_str(&self.prefix);
        page.push_str(&escape_html(title));
        page.push_str(&self.middle);
        write_content(&mut page);
        page.push_str(&self.suffix);
        page
    }
}

pub fn load(path: Option<&Path>) -> anyhow::Result<Template> {
    let source = match path {
        Some(path) => std::fs::read_to_string(path)
            .with_context(|| format!("failed to read markdown.template {}", path.display()))?,
        None => DEFAULT_TEMPLATE.to_string(),
    };

    Template::parse(&source).with_context(|| match path {
        Some(path) => format!("invalid markdown.template {}", path.display()),
        None => "invalid built-in template".to_string(),
    })
}

fn escape_html(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for character in input.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMPLE: &str = "<title>{{title}}</title><main>{{content}}</main>";

    #[test]
    fn accepts_a_valid_template() {
        let template = Template::parse(SIMPLE).unwrap();
        assert_eq!(
            template.render("A & B", "<p>body</p>"),
            "<title>A &amp; B</title><main><p>body</p></main>"
        );
    }

    #[test]
    fn rejects_missing_placeholders() {
        for source in ["<main>{{content}}</main>", "<title>{{title}}</title>"] {
            assert!(Template::parse(source).is_err(), "{source}");
        }
    }

    #[test]
    fn rejects_repeated_placeholders() {
        for source in [
            "{{title}}{{title}}{{content}}",
            "{{title}}{{content}}{{content}}",
        ] {
            assert!(Template::parse(source).is_err(), "{source}");
        }
    }

    #[test]
    fn rejects_content_before_title() {
        assert!(Template::parse("{{content}}{{title}}").is_err());
    }

    #[test]
    fn leaves_placeholders_in_content_alone() {
        let template = Template::parse(SIMPLE).unwrap();
        let page = template.render("Title", "{{title}} and {{content}}");
        assert!(page.contains("<main>{{title}} and {{content}}</main>"));
    }

    #[test]
    fn built_in_template_is_valid() {
        let template = load(None).unwrap();
        assert!(template.render("T", "C").contains("C"));
    }

    #[test]
    fn hashes_the_template_source() {
        let one = Template::parse(SIMPLE).unwrap();
        assert_eq!(one.hash(), Template::parse(SIMPLE).unwrap().hash());
        assert_ne!(
            one.hash(),
            Template::parse("{{title}}{{content}}x").unwrap().hash()
        );
    }

    #[test]
    fn built_in_template_handles_wide_tables_and_block_characters() {
        assert!(DEFAULT_TEMPLATE.contains("overflow-x: auto"));
        assert!(DEFAULT_TEMPLATE.contains("monospace"));
        assert!(DEFAULT_TEMPLATE.contains("border"));
    }

    #[test]
    fn reloads_a_changed_file_and_keeps_the_last_good_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("template.html");

        std::fs::write(&path, "<title>{{title}}</title>one {{content}}").unwrap();
        let store = TemplateStore::new(Some(path.clone())).unwrap();
        assert!(store.current().render("T", "C").contains("one C"));

        std::fs::write(&path, "<title>{{title}}</title>two-longer {{content}}").unwrap();
        assert!(store.current().render("T", "C").contains("two-longer C"));

        std::fs::write(&path, "<p>bad</p>").unwrap();
        assert!(store.current().render("T", "C").contains("two-longer C"));

        std::fs::write(&path, "<title>{{title}}</title>three {{content}}").unwrap();
        assert!(store.current().render("T", "C").contains("three C"));

        std::fs::remove_file(&path).unwrap();
        assert!(store.current().render("T", "C").contains("three C"));

        std::fs::write(&path, "<title>{{title}}</title>four {{content}}").unwrap();
        assert!(store.current().render("T", "C").contains("four C"));
    }
}
