use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::template::Template;

#[derive(Debug)]
pub enum Error {
    TooLarge,
    InvalidUtf8,
    Io(std::io::Error),
    /// The render task failed or its semaphore closed.
    TaskFailed,
}

pub fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
}

#[cfg(test)]
pub(crate) fn render_count(path: &Path) -> usize {
    render_counts::get(path)
}

/// Test-only per-file render counter, so tests can prove once-only rendering.
#[cfg(test)]
mod render_counts {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, MutexGuard};

    static COUNTS: LazyLock<Mutex<HashMap<PathBuf, usize>>> = LazyLock::new(Default::default);

    fn lock() -> MutexGuard<'static, HashMap<PathBuf, usize>> {
        COUNTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn record(path: &Path) {
        *lock().entry(path.to_path_buf()).or_default() += 1;
    }

    pub fn get(path: &Path) -> usize {
        lock().get(path).copied().unwrap_or(0)
    }
}

/// Bump when rendered output can change for the same source and template.
pub const RENDER_VERSION: u32 = 1;

pub fn render(path: &Path, max_bytes: u64, template: &Template) -> Result<String, Error> {
    #[cfg(test)]
    render_counts::record(path);
    let metadata = std::fs::metadata(path).map_err(Error::Io)?;
    if metadata.len() > max_bytes {
        return Err(Error::TooLarge);
    }

    let bytes = std::fs::read(path).map_err(Error::Io)?;
    let Ok(text) = String::from_utf8(bytes) else {
        tracing::error!(path = %path.display(), "markdown file is not valid UTF-8");
        return Err(Error::InvalidUtf8);
    };

    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES;

    let title = first_h1_title(&text, options).unwrap_or_else(|| {
        path.file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
    });

    // Reserve about 3.2x the source size for the rendered HTML.
    let capacity = text.len().saturating_mul(32) / 10;
    Ok(template.render_with(&title, capacity, |page| {
        pulldown_cmark::html::push_html(
            page,
            with_heading_anchors(Parser::new_ext(&text, options)),
        );
    }))
}

fn with_heading_anchors<'a>(
    events: impl Iterator<Item = Event<'a>>,
) -> impl Iterator<Item = Event<'a>> {
    HeadingAnchors {
        events,
        used: HashSet::new(),
        next_suffix: HashMap::new(),
        queue: VecDeque::new(),
    }
}

struct HeadingAnchors<'a, I> {
    events: I,
    used: HashSet<String>,
    next_suffix: HashMap<String, usize>,
    queue: VecDeque<Event<'a>>,
}

impl<'a, I: Iterator<Item = Event<'a>>> Iterator for HeadingAnchors<'a, I> {
    type Item = Event<'a>;

    fn next(&mut self) -> Option<Event<'a>> {
        if let Some(event) = self.queue.pop_front() {
            return Some(event);
        }

        let event = self.events.next()?;
        let (level, classes, attrs) = match event {
            Event::Start(Tag::Heading {
                level,
                classes,
                attrs,
                ..
            }) => (level, classes, attrs),
            other => return Some(other),
        };

        let mut content = Vec::new();
        let mut text = String::new();
        for event in self.events.by_ref() {
            match &event {
                Event::Text(value) | Event::Code(value) => text.push_str(value),
                Event::SoftBreak | Event::HardBreak => text.push(' '),
                _ => {}
            }
            let end = matches!(&event, Event::End(TagEnd::Heading(_)));
            content.push(event);
            if end {
                break;
            }
        }

        let id = unique_heading_id(&text, &mut self.used, &mut self.next_suffix);
        self.queue.push_back(Event::Start(Tag::Heading {
            level,
            id: if id.is_empty() { None } else { Some(id.into()) },
            classes,
            attrs,
        }));
        self.queue.extend(content);
        self.next()
    }
}

fn heading_slug(text: &str) -> String {
    let mut slug = String::with_capacity(text.len());
    for character in text.trim().to_lowercase().chars() {
        match character {
            ' ' => slug.push('-'),
            character if character.is_alphanumeric() || character == '-' || character == '_' => {
                slug.push(character);
            }
            _ => {}
        }
    }
    slug
}

fn unique_heading_id(
    text: &str,
    used: &mut HashSet<String>,
    next_suffix: &mut HashMap<String, usize>,
) -> String {
    let base = heading_slug(text);
    if base.is_empty() {
        return base;
    }
    if used.insert(base.clone()) {
        return base;
    }

    // Remember where this base stopped so a page with many equal headings
    // stays linear instead of rescanning every suffix.
    let suffix = next_suffix.entry(base.clone()).or_insert(1);
    loop {
        let candidate = format!("{base}-{suffix}");
        *suffix += 1;
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
}

/// The first H1 that starts within the first 100 parser events.
fn first_h1_title(text: &str, options: Options) -> Option<String> {
    let mut title: Option<String> = None;
    let mut capturing = false;

    for (index, event) in Parser::new_ext(text, options).enumerate() {
        if index >= 100 && title.is_none() {
            break;
        }
        if title.is_none()
            && matches!(
                &event,
                Event::Start(Tag::Heading {
                    level: HeadingLevel::H1,
                    ..
                })
            )
        {
            title = Some(String::new());
            capturing = true;
            continue;
        }
        if capturing {
            match event {
                Event::End(TagEnd::Heading(HeadingLevel::H1)) => break,
                Event::Text(text)
                | Event::Code(text)
                | Event::Html(text)
                | Event::InlineHtml(text) => {
                    if let Some(title) = title.as_mut() {
                        title.push_str(&text);
                    }
                }
                Event::SoftBreak | Event::HardBreak => {
                    if let Some(title) = title.as_mut() {
                        title.push(' ');
                    }
                }
                _ => {}
            }
        }
    }

    title
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;

    fn builtin_template() -> Template {
        crate::template::load(None).unwrap()
    }

    fn rendered(name: &str, markdown: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        fs::write(&path, markdown).unwrap();
        render(&path, u64::MAX, &builtin_template()).unwrap()
    }

    fn rendered_fixture(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        render(&path, 8 * 1024 * 1024, &builtin_template()).unwrap()
    }

    fn assert_html_fixture(name: &str) {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let template = Template::parse("<title>{{title}}</title><main>{{content}}</main>").unwrap();
        let actual = render(&dir.join(format!("{name}.md")), 8 * 1024 * 1024, &template).unwrap();
        let expected = fs::read_to_string(dir.join(format!("{name}.html"))).unwrap();
        assert_eq!(actual, expected, "{name}");
    }

    fn heading_ids(html: &str) -> HashSet<String> {
        let mut ids = HashSet::new();
        for level in 1..=6 {
            let needle = format!("<h{level} id=\"");
            let mut rest = html;
            while let Some(start) = rest.find(&needle) {
                let after = &rest[start + needle.len()..];
                let Some(end) = after.find('"') else {
                    break;
                };
                ids.insert(after[..end].to_string());
                rest = &after[end..];
            }
        }
        ids
    }

    fn anchors(html: &str) -> Vec<String> {
        let mut links = Vec::new();
        let mut rest = html;
        while let Some(start) = rest.find("<a href=\"") {
            let after = &rest[start + "<a href=\"".len()..];
            let Some(end) = after.find('"') else {
                break;
            };
            links.push(after[..end].to_string());
            rest = &after[end..];
        }
        links
    }

    #[test]
    fn detects_markdown_extension_case_insensitively() {
        assert!(is_markdown(Path::new("a.md")));
        assert!(is_markdown(Path::new("a.MD")));
        assert!(is_markdown(Path::new("a.Md")));
        assert!(!is_markdown(Path::new("a.html")));
        assert!(!is_markdown(Path::new("a")));
    }

    #[test]
    fn renders_commonmark_blocks() {
        let html = rendered(
            "file.md",
            "# Title\n\n- one\n- two\n\n[link](https://example.com) and ![img](pic.png)\n\n```\ncode\n```\n",
        );
        assert!(html.contains("<h1 id=\"title\">Title</h1>"));
        assert!(html.contains("<ul>"));
        assert!(html.contains("<li>one</li>"));
        assert!(html.contains("<a href=\"https://example.com\">link</a>"));
        assert!(html.contains("<img src=\"pic.png\""));
        assert!(html.contains("<pre><code>code"));
        assert!(html.contains("<meta charset=\"utf-8\">"));
        assert!(html.contains("width=device-width"));
        assert!(html.contains("<title>Title</title>"));
    }

    #[test]
    fn uses_first_h1_as_title() {
        let html = rendered("file.md", "intro\n\n# Real Title\n\nmore");
        assert!(html.contains("<title>Real Title</title>"));
    }

    #[test]
    fn falls_back_to_the_file_name_without_h1() {
        let html = rendered("file.md", "no heading here");
        assert!(html.contains("<title>file.md</title>"));
    }

    #[test]
    fn ignores_h1_after_first_100_events() {
        let markdown = format!("{}# Late", "text\n\n".repeat(40));
        let html = rendered("file.md", &markdown);
        assert!(html.contains("<title>file.md</title>"));
        assert!(html.contains("<h1 id=\"late\">Late</h1>"));
    }

    #[test]
    fn escapes_html_in_the_h1_title() {
        let html = rendered("file.md", "# <script>alert(1)</script>\n");
        assert!(html.contains("<title>&lt;script&gt;alert(1)&lt;/script&gt;</title>"));
        assert!(!html.contains("<title><script>"));
    }

    #[test]
    fn makes_github_style_heading_ids() {
        let html = rendered(
            "file.md",
            "# 1 Igglybuff\n\n# 34 Nidoran♀\n\n# 144 Mime Jr.\n\n# Use `foo_bar` now\n\n# Pokémon\n",
        );
        for id in [
            "1-igglybuff",
            "34-nidoran",
            "144-mime-jr",
            "use-foo_bar-now",
            "pokémon",
        ] {
            assert!(html.contains(&format!("id=\"{id}\"")), "{id}");
        }
    }

    #[test]
    fn makes_duplicate_heading_ids_unique() {
        let html = rendered("file.md", "# Same\n\n# Same\n\n# Same-1\n\n# Same\n");
        let ids = heading_ids(&html);
        assert_eq!(
            ids,
            HashSet::from([
                "same".to_string(),
                "same-1".to_string(),
                "same-1-1".to_string(),
                "same-2".to_string(),
            ])
        );
    }

    #[test]
    fn handles_empty_headings() {
        let html = rendered("file.md", "#\n\n#   \n\n# Ok\n");
        assert!(!html.contains("id=\"\""));
        let ids = heading_ids(&html);
        assert_eq!(ids.len(), 1);
        assert!(ids.contains("ok"));
    }

    #[test]
    fn fixture_anchor_links_resolve() {
        let fixtures = ["POKEDEX.md", "MOVES.md", "TRAINERS.md"];
        let mut ids: HashMap<&str, HashSet<String>> = HashMap::new();
        let mut links = Vec::new();

        for name in fixtures {
            let html = rendered_fixture(name);
            ids.insert(name, heading_ids(&html));
            links.extend(anchors(&html).into_iter().map(|href| (name, href)));
        }

        let mut checked = 0;
        for (source, href) in links {
            let Some((target, fragment)) = href.split_once('#') else {
                continue;
            };
            if fragment.is_empty() {
                continue;
            }
            let target_file = if target.is_empty() {
                source
            } else {
                let Some(name) = Path::new(target).file_name().and_then(|name| name.to_str())
                else {
                    continue;
                };
                name
            };
            let Some(target_ids) = ids.get(target_file) else {
                continue;
            };
            let fragment = percent_encoding::percent_decode_str(fragment).decode_utf8_lossy();
            checked += 1;
            assert!(
                target_ids.contains(fragment.as_ref()),
                "{source}: broken link {href}"
            );
        }
        assert!(checked > 10_000, "only {checked} anchor links checked");
    }

    #[test]
    fn escapes_the_file_name_in_the_title() {
        let html = rendered("<script>.md", "hi");
        assert!(html.contains("<title>&lt;script&gt;.md</title>"));
        assert!(!html.contains("<title><script>"));
    }

    #[test]
    fn renders_tables_fixture() {
        let html = rendered_fixture("tables.md");
        assert_eq!(html.matches("<table>").count(), 2);
        assert!(html.contains("<th>Name</th>"));
        assert!(html.contains("<td>Bulbasaur</td>"));
        assert!(html.contains("<hr"));
    }

    #[test]
    fn renders_strikethrough_fixture() {
        let html = rendered_fixture("strikethrough.md");
        assert!(html.contains("<del>struck</del>"));
    }

    #[test]
    fn renders_tasklists_fixture() {
        let html = rendered_fixture("tasklists.md");
        assert_eq!(html.matches("type=\"checkbox\"").count(), 2);
        assert!(html.contains("checked"));
    }

    #[test]
    fn renders_footnotes_fixture() {
        let html = rendered_fixture("footnotes.md");
        assert!(html.contains("footnote-reference"));
        assert!(html.contains("footnote-definition"));
        assert!(html.contains("The note."));
    }

    #[test]
    fn renders_hard_break_and_sub_link_fixture() {
        let html = rendered_fixture("inline.md");
        assert!(html.contains("<br"));
        assert!(html.contains("<sub><a href=\"https://example.com\">a link</a></sub>"));
    }

    #[test]
    fn script_blocks_stay_unchanged() {
        assert_html_fixture("html_script");
    }

    #[test]
    fn style_comments_and_inline_html_survive() {
        assert_html_fixture("html_style");
    }

    #[test]
    fn markdown_in_divs_follows_blank_lines() {
        assert_html_fixture("html_div");
    }

    #[test]
    fn html_in_code_is_escaped() {
        assert_html_fixture("html_code");
    }

    #[test]
    fn button_and_script_survive() {
        assert_html_fixture("html_button");
    }

    #[test]
    fn renders_pokedex_tables() {
        let html = rendered_fixture("POKEDEX.md");
        assert_eq!(html.matches("<table>").count(), 601);
    }

    #[test]
    fn leaves_template_placeholders_in_markdown_alone() {
        let html = rendered("file.md", "{{title}} and {{content}}");
        assert!(html.contains("<p>{{title}} and {{content}}</p>"));
    }

    #[test]
    fn rejects_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.md");
        fs::write(&path, [0xff, 0xfe]).unwrap();
        assert!(matches!(
            render(&path, u64::MAX, &builtin_template()),
            Err(Error::InvalidUtf8)
        ));
    }

    #[test]
    fn rejects_files_over_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.md");
        fs::write(&path, b"abc").unwrap();
        assert!(matches!(
            render(&path, 2, &builtin_template()),
            Err(Error::TooLarge)
        ));
        assert!(render(&path, 3, &builtin_template()).is_ok());
    }

    /// Run with: cargo test --release -- --ignored --nocapture benchmark_pokedex_render
    #[test]
    #[ignore = "benchmark"]
    fn benchmark_pokedex_render() {
        use std::time::Instant;

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/POKEDEX.md");
        let source = fs::read_to_string(&fixture).unwrap();
        let repeated = source.repeat(3);

        let dir = tempfile::tempdir().unwrap();
        let one = dir.path().join("pokedex.md");
        let three = dir.path().join("pokedex-3x.md");
        fs::write(&one, &source).unwrap();
        fs::write(&three, &repeated).unwrap();

        let template = builtin_template();
        let one_label = format!("POKEDEX.md ({} KiB)", source.len() / 1024);
        let three_label = format!("POKEDEX x3 ({} KiB)", repeated.len() / 1024);

        for (label, path) in [(one_label, one), (three_label, three)] {
            render(&path, 8 * 1024 * 1024, &template).unwrap();

            const RUNS: usize = 51;
            let mut times = Vec::with_capacity(RUNS);
            for _ in 0..RUNS {
                let started = Instant::now();
                let html = render(&path, 8 * 1024 * 1024, &template).unwrap();
                times.push(started.elapsed());
                std::hint::black_box(html);
            }
            times.sort_unstable();
            println!(
                "{label}: median {:?}, min {:?}, max {:?}",
                times[RUNS / 2],
                times[0],
                times[RUNS - 1]
            );
        }

        let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
        for line in status.lines().filter(|line| line.starts_with("VmHWM")) {
            println!("peak memory: {}", line.trim());
        }
    }
}
