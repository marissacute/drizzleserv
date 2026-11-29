use std::path::Path;

use anyhow::Context as _;

const DEFAULT_TEMPLATE: &str = include_str!("default.html");
const TITLE: &str = "{{title}}";
const CONTENT: &str = "{{content}}";

pub struct Template {
    prefix: String,
    middle: String,
    suffix: String,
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

        Ok(Self {
            prefix: source[..title].to_string(),
            middle: source[title + TITLE.len()..content].to_string(),
            suffix: source[content + CONTENT.len()..].to_string(),
        })
    }

    pub fn render(&self, title: &str, content: &str) -> String {
        let mut page = String::with_capacity(
            self.prefix.len() + title.len() + self.middle.len() + content.len() + self.suffix.len(),
        );
        page.push_str(&self.prefix);
        page.push_str(&escape_html(title));
        page.push_str(&self.middle);
        page.push_str(content);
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
    fn built_in_template_handles_wide_tables_and_block_characters() {
        assert!(DEFAULT_TEMPLATE.contains("overflow-x: auto"));
        assert!(DEFAULT_TEMPLATE.contains("monospace"));
        assert!(DEFAULT_TEMPLATE.contains("border"));
    }
}
