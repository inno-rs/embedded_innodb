//! Builds the book into `target/book` (or the folder given as argument):
//!
//! ```sh
//! cargo run -p book
//! ```
//!
//! The chapters in `book/chapters` are copied as they are. The Markdown files
//! in `book/reference` become pages in the same design, in the order of its
//! `SUMMARY.md`. A link to a page or a heading that doesn't exist is an error.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
};

use pulldown_cmark::{CowStr, Event, Options, Parser, Tag, TagEnd, html};

const TITLE: &str = "InnoDB, page by page";
const EDIT: &str =
    "https://github.com/inno-rs/embedded_innodb/edit/main/book/reference";

/// A line of `SUMMARY.md`.
#[derive(Debug, PartialEq)]
enum Item {
    /// Empty for pages outside the parts, which follow a `---`.
    Part(String),
    /// `path` has no extension. `sub` is set for an indented entry.
    Page { title: String, path: String, sub: bool },
}

fn parse_summary(text: &str) -> Vec<Item> {
    text.lines()
        .filter_map(|line| {
            if let Some(part) = line.strip_prefix("# ") {
                return Some(Item::Part(part.into()));
            }
            if line == "---" {
                return Some(Item::Part(String::new()));
            }
            let (title, path) = line.split_once('[')?.1.split_once("](")?;
            Some(Item::Page {
                title: title.into(),
                path: path.split_once(".md)")?.0.into(),
                sub: line.starts_with(' '),
            })
        })
        .collect()
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The id of a heading, made as mdBook did, so that old links still work.
fn heading_id(text: &str, seen: &mut HashMap<String, usize>) -> String {
    let id: String = text
        .trim()
        .chars()
        .filter_map(|c| match c {
            c if c.is_alphanumeric() || c == '_' || c == '-' => {
                Some(c.to_ascii_lowercase())
            }
            c if c.is_whitespace() => Some('-'),
            _ => None,
        })
        .collect();
    let n = seen.entry(id.clone()).or_insert(0);
    *n += 1;
    if *n == 1 { id } else { format!("{id}-{}", *n - 1) }
}

/// A link between Markdown files as a link between pages.
fn page_link(url: &str) -> Option<String> {
    let (path, anchor) = match url.split_once('#') {
        Some((p, a)) => (p, format!("#{a}")),
        None => (url, String::new()),
    };
    let path = path.strip_suffix(".md").filter(|p| !p.contains("://"))?;
    Some(format!("{path}.html{anchor}"))
}

fn render(markdown: &str) -> String {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS;
    let mut events: Vec<Event> = Parser::new_ext(markdown, options).collect();
    let mut seen = HashMap::new();
    let mut start = 0;
    for i in 0..events.len() {
        match &events[i] {
            Event::Start(Tag::Heading { .. }) => start = i,
            Event::End(TagEnd::Heading(_)) => {
                let text: String = events[start..i]
                    .iter()
                    .filter_map(|e| match e {
                        Event::Text(t) | Event::Code(t) => Some(t.as_ref()),
                        _ => None,
                    })
                    .collect();
                if let Event::Start(Tag::Heading { id, .. }) =
                    &mut events[start]
                {
                    *id = Some(heading_id(&text, &mut seen).into());
                }
            }
            _ => {}
        }
    }
    let events = events.into_iter().map(|e| match e {
        Event::Start(Tag::Link { link_type, dest_url, title, id }) => {
            let dest_url = page_link(&dest_url).map_or(dest_url, CowStr::from);
            Event::Start(Tag::Link { link_type, dest_url, title, id })
        }
        e => e,
    });
    let mut out = String::new();
    html::push_html(&mut out, events);
    out.replace("<table>", "<div class=\"table\"><table>")
        .replace("</table>", "</table></div>")
}

/// The contents list: all parts, and the pages of the part that `here` is in.
fn contents(items: &[Item], here: &str, root: &str) -> String {
    let mut out = String::new();
    let mut parts: Vec<(&str, Vec<&Item>)> = vec![("", Vec::new())];
    for item in items {
        match item {
            Item::Part(name) => parts.push((name, Vec::new())),
            page => parts.last_mut().unwrap().1.push(page),
        }
    }
    for (name, pages) in parts {
        let inside =
            |p: &&Item| matches!(p, Item::Page { path, .. } if path == here);
        if !name.is_empty() {
            let open = if pages.iter().any(inside) { " open" } else { "" };
            out +=
                &format!("<details{open}><summary>{}</summary>", escape(name));
        }
        out += "<ul>";
        for page in pages {
            let Item::Page { title, path, sub } = page else { continue };
            let class = if *sub { " class=\"sub\"" } else { "" };
            let current =
                if path == here { " aria-current=\"page\"" } else { "" };
            out += &format!(
                "<li{class}><a href=\"{root}{path}.html\"{current}>{}</a></li>",
                escape(title)
            );
        }
        out += "</ul>";
        if !name.is_empty() {
            out += "</details>";
        }
    }
    out
}

/// A whole page. `root` leads from its folder to the top of the book.
fn page(title: &str, root: &str, toc: &str, body: &str) -> String {
    let title = escape(title);
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} | {TITLE}</title>
<link rel="stylesheet" href="{root}css/book.css">
</head>
<body class="reference">
<div class="layout">
<details class="toc"><summary>Contents</summary>
<nav><a class="home" href="{root}index.html">{TITLE}</a>
<a class="home" href="{root}reference.html">Reference</a>
{toc}</nav></details>
<main>
{body}</main>
</div>
<script src="{root}js/shell.js"></script>
</body>
</html>
"#
    )
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let to = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

/// The files below `dir` with extension `ext`, as paths relative to it.
fn files(dir: &Path, ext: &str) -> std::io::Result<BTreeSet<PathBuf>> {
    let mut found = BTreeSet::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for entry in fs::read_dir(d)? {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == ext) {
                found.insert(path.strip_prefix(dir).unwrap().into());
            }
        }
    }
    Ok(found)
}

/// The values of an attribute in a page, such as all `href="..."`.
fn attributes<'a>(
    html: &'a str,
    name: &str,
) -> impl Iterator<Item = &'a str> + use<'a> {
    let start = format!(" {name}=\"");
    html.split('<')
        .filter_map(move |tag| {
            let tag = tag.split('>').next()?;
            let (_, value) = tag.split_once(start.as_str())?;
            value.split('"').next()
        })
        .collect::<Vec<_>>()
        .into_iter()
}

/// `path` without its `..` parts. `None` if it leaves the book.
fn normalize(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in path {
        if part != ".." {
            out.push(part);
        } else if !out.pop() {
            return None;
        }
    }
    Some(out)
}

/// The links within the book that lead nowhere.
fn broken_links(out: &Path) -> std::io::Result<Vec<String>> {
    let mut pages = BTreeMap::new();
    for path in files(out, "html")? {
        let text = fs::read_to_string(out.join(&path))?;
        pages.insert(path, text);
    }
    let mut broken = Vec::new();
    for (path, text) in &pages {
        for url in attributes(text, "href").chain(attributes(text, "src")) {
            if url.contains("://") || url.starts_with("mailto:") {
                continue;
            }
            let (file, anchor) = url.split_once('#').unwrap_or((url, ""));
            let target = if file.is_empty() {
                Some(path.clone())
            } else {
                normalize(&path.parent().unwrap().join(file))
            };
            let good = target.is_some_and(|t| {
                out.join(&t).is_file()
                    && (anchor.is_empty()
                        || pages.get(&t).is_some_and(|p| {
                            attributes(p, "id").any(|id| id == anchor)
                        }))
            });
            if !good {
                broken.push(format!("{}: {url}", path.display()));
            }
        }
    }
    Ok(broken)
}

fn build(book: &Path, out: &Path) -> std::io::Result<Vec<String>> {
    let reference = book.join("reference");
    if out.exists() {
        fs::remove_dir_all(out)?;
    }
    copy_dir(&book.join("chapters"), out)?;

    let items =
        parse_summary(&fs::read_to_string(reference.join("SUMMARY.md"))?);
    let pages: Vec<(&str, &str)> = items
        .iter()
        .filter_map(|i| match i {
            Item::Page { title, path, .. } => Some((&**title, &**path)),
            Item::Part(_) => None,
        })
        .collect();
    for (i, (title, path)) in pages.iter().enumerate() {
        let root = "../".repeat(path.matches('/').count());
        let text = fs::read_to_string(reference.join(format!("{path}.md")))?;
        let link = |(title, path): &(&str, &str), rel: &str| {
            let text = escape(title);
            let text = match rel {
                "prev" => format!("&lt;- {text}"),
                _ => format!("{text} -&gt;"),
            };
            format!(
                "<a class=\"{rel}\" rel=\"{rel}\" href=\"{root}{path}.html\">{text}</a>"
            )
        };
        let prev = i.checked_sub(1).map(|i| link(&pages[i], "prev"));
        let next = pages.get(i + 1).map(|p| link(p, "next"));
        let body = format!(
            "{}<p class=\"more\"><a href=\"{EDIT}/{path}.md\">Edit this page</a></p>\n\
             <nav class=\"turn\" aria-label=\"Pages\">{}{}</nav>\n",
            render(&text),
            prev.unwrap_or_default(),
            next.unwrap_or_default(),
        );
        let to = out.join(format!("{path}.html"));
        if to.exists() {
            return Err(std::io::Error::other(format!(
                "{path} is a chapter and a reference page"
            )));
        }
        fs::create_dir_all(to.parent().unwrap())?;
        fs::write(
            to,
            page(title, &root, &contents(&items, path, &root), &body),
        )?;
    }

    let list = contents(&items, "", "").replace("<details>", "<details open>");
    let body = format!(
        "<h1>Reference</h1>\n<p class=\"lead\">The exact bytes, the API, and \
         how this port is built and tested. The <a href=\"index.html\">chapters\
         </a> explain the ideas behind it.</p>\n<div class=\"parts\">{list}</div>\n"
    );
    fs::write(out.join("reference.html"), page("Reference", "", "", &body))?;

    let mut problems = broken_links(out)?;
    let listed: BTreeSet<PathBuf> =
        pages.iter().map(|(_, p)| format!("{p}.md").into()).collect();
    for file in files(&reference, "md")? {
        if file != Path::new("SUMMARY.md") && !listed.contains(&file) {
            problems.push(format!("{} isn't in SUMMARY.md", file.display()));
        }
    }
    Ok(problems)
}

fn main() -> ExitCode {
    let book = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = std::env::args_os()
        .nth(1)
        .map_or_else(|| book.join("../target/book"), PathBuf::from);
    match build(book, &out) {
        Ok(problems) if problems.is_empty() => {
            println!("{}", out.join("index.html").display());
            ExitCode::SUCCESS
        }
        Ok(problems) => {
            for p in &problems {
                eprintln!("broken link: {p}");
            }
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heading_ids_are_those_of_mdbook() {
        let mut seen = HashMap::new();
        for (text, id) in [
            ("Big endian, via mach_*", "big-endian-via-mach_"),
            ("rem and page — current state", "rem-and-page--current-state"),
            ("Costs", "costs"),
            ("Costs", "costs-1"),
        ] {
            assert_eq!(heading_id(text, &mut seen), id);
        }
    }

    #[test]
    fn links_between_markdown_files_lead_to_pages() {
        assert_eq!(page_link("../a/b.md#c").unwrap(), "../a/b.html#c");
        assert_eq!(page_link("https://example.com/a.md"), None);
        assert_eq!(page_link("../keys.html"), None);
        assert_eq!(page_link("#here"), None);
    }

    #[test]
    fn the_summary_gives_parts_and_pages() {
        let page = |title: &str, path: &str, sub| Item::Page {
            title: title.into(),
            path: path.into(),
            sub,
        };
        assert_eq!(
            parse_summary(
                "# Summary\n\n[A](a.md)\n- [B: b](x/b.md)\n  - [C](x/c.md)\n---\n"
            ),
            [
                Item::Part("Summary".into()),
                page("A", "a", false),
                page("B: b", "x/b", false),
                page("C", "x/c", true),
                Item::Part(String::new()),
            ]
        );
    }

    #[test]
    fn the_book_has_no_broken_links() {
        let out = std::env::temp_dir()
            .join(format!("innodb-book-{}", std::process::id()));
        let book = Path::new(env!("CARGO_MANIFEST_DIR"));
        let problems = build(book, &out).unwrap();
        fs::remove_dir_all(&out).unwrap();
        assert_eq!(problems, Vec::<String>::new());
    }

    /// Code is highlighted (js/shell.js) if its block names a language that
    /// the script knows.
    #[test]
    fn code_blocks_name_their_language() {
        let out = std::env::temp_dir()
            .join(format!("innodb-book-code-{}", std::process::id()));
        let book = Path::new(env!("CARGO_MANIFEST_DIR"));
        build(book, &out).unwrap();
        let mut plain = Vec::new();
        for page in files(&out, "html").unwrap() {
            let text = fs::read_to_string(out.join(&page)).unwrap();
            for block in text.split("<pre").skip(1) {
                let known = ["rust", "c", "sh", "text"].iter().any(|l| {
                    block.starts_with(&format!("><code class=\"language-{l}"))
                });
                if !known {
                    let start: String = block.chars().take(60).collect();
                    plain.push(format!("{}: {start}", page.display()));
                }
            }
        }
        fs::remove_dir_all(&out).unwrap();
        assert_eq!(plain, Vec::<String>::new());
    }

    /// The colours that are written in `text` itself, instead of taken from
    /// the palette: `#fff`, `rgb(...)` or `white`. A `#` in running text or in
    /// a link is no colour, so in scripts and pages it counts only after a
    /// quote, a colon or a space inside of a string or a tag.
    fn colours(text: &str, ext: &str) -> Vec<String> {
        const NAMES: [&str; 14] = [
            "white", "black", "gray", "grey", "red", "green", "blue",
            "yellow", "orange", "purple", "violet", "pink", "gold", "silver",
        ];
        let word = |c: char| c.is_ascii_alphanumeric() || "-_".contains(c);
        let mut found = Vec::new();
        for (at, _) in text.match_indices('#') {
            let (before, after) = (&text[..at], &text[at + 1..]);
            let len = after.find(|c| !word(c)).unwrap_or(after.len());
            let hex = after[..len].chars().all(|c| c.is_ascii_hexdigit());
            let value = match ext {
                "css" => true,
                _ => {
                    before.ends_with(['"', '\'', '`', ':'])
                        && !before.ends_with("href=\"")
                        || before.ends_with(": ")
                }
            };
            if hex && value && [3, 4, 6, 8].contains(&len) {
                found.push(text[at..=at + len].to_string());
            }
        }
        for name in ["rgb(", "rgba(", "hsl(", "hsla(", "oklch(", "color-mix("]
        {
            for (at, _) in text.match_indices(name) {
                // `rgb(a)` is a function of kit.js.
                let digit = text[at + name.len()..].starts_with(|c: char| {
                    c.is_ascii_digit() || name == "color-mix("
                });
                if digit && !text[..at].ends_with(word) {
                    found.push(name.to_string());
                }
            }
        }
        for name in NAMES {
            for (at, _) in text.match_indices(name) {
                let (before, after) = (&text[..at], &text[at + name.len()..]);
                let value = match ext {
                    "css" => {
                        !before.ends_with(word) && !after.starts_with(word)
                    }
                    // In a `style` attribute, a name has no quotes.
                    "html" if before.ends_with([':', ' ']) => {
                        let before = before.trim_end();
                        ["color:", "background:", "fill:", "stroke:"]
                            .iter()
                            .any(|p| before.ends_with(p))
                    }
                    _ => ['"', '\''].iter().any(|&q| {
                        [": ", ":", "= ", "? ", ", ", "fill=", "stroke="]
                            .iter()
                            .any(|p| before.ends_with(&format!("{p}{q}")))
                            && after.starts_with(q)
                    }),
                };
                if value {
                    found.push(name.to_string());
                }
            }
        }
        found
    }

    /// `text` without the comments of a style sheet.
    fn without_comments(text: &str) -> String {
        text.split("/*")
            .enumerate()
            .map(|(i, s)| match i {
                0 => s,
                _ => s.split_once("*/").map_or("", |(_, rest)| rest),
            })
            .collect()
    }

    /// Every colour of the book is in the palette at the top of
    /// css/book.css. Only code blocks have others, those of Atom One Dark.
    #[test]
    fn all_colours_are_in_the_palette() {
        const ATOM_ONE_DARK: [&str; 10] = [
            "#282c34", "#abb2bf", "#5c6370", "#c678dd", "#98c379", "#d19a66",
            "#e5c07b", "#61afef", "#e06c75", "#56b6c2",
        ];
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("chapters");
        let css = without_comments(
            &fs::read_to_string(dir.join("css/book.css")).unwrap(),
        );
        let start = css.find(":root {").unwrap();
        let end = start + css[start..].find('}').unwrap();
        let names: BTreeSet<&str> = css[start..end]
            .lines()
            .filter_map(|l| l.trim().strip_prefix("--")?.split_once(':'))
            .map(|(name, _)| name)
            .collect();
        assert!(names.contains("yellow"));

        let mut wrong = Vec::new();
        for ext in ["css", "js", "html"] {
            for path in files(&dir, ext).unwrap() {
                let mut text = fs::read_to_string(dir.join(&path)).unwrap();
                if path == Path::new("css/book.css") {
                    text = format!("{}{}", &css[..start], &css[end..]);
                } else if ext == "css" {
                    text = without_comments(&text);
                }
                let mut bad = colours(&text, ext);
                if path == Path::new("css/book.css") {
                    bad.retain(|c| !ATOM_ONE_DARK.contains(&&**c));
                }
                // A name that doesn't exist gives no colour, and no error.
                for (at, _) in text.match_indices("var(--") {
                    let name =
                        text[at + 6..].split([')', ',']).next().unwrap();
                    if !names.contains(name)
                        && !["n", "cols", "bg", "fg"].contains(&name)
                    {
                        bad.push(format!("var(--{name})"));
                    }
                }
                if ext == "js" {
                    for (at, _) in text.match_indices("C.") {
                        let name = text[at + 2..]
                            .split(|c: char| !c.is_ascii_alphanumeric())
                            .next()
                            .unwrap();
                        let first = text[..at].ends_with(|c: char| {
                            c.is_ascii_alphanumeric() || "._$".contains(c)
                        });
                        if !first
                            && name
                                .starts_with(|c: char| c.is_ascii_lowercase())
                            && name != "light"
                            && !names.contains(name)
                        {
                            bad.push(format!("C.{name}"));
                        }
                    }
                }
                wrong.extend(
                    bad.iter().map(|c| format!("{}: {c}", path.display())),
                );
            }
        }
        assert_eq!(wrong, Vec::<String>::new());
    }

    #[test]
    fn colours_are_found() {
        for (text, ext, n) in [
            ("a { color: #fff; border: 1px solid #1f1138 }", "css", 2),
            ("a { background: rgba(0, 0, 0, .5); color: white }", "css", 2),
            ("a { white-space: pre; color: var(--yellow) }", "css", 0),
            ("rect(x, \"#ffffff\", { stroke: 'red', fill: rgb(a) })", "js", 2),
            ("say: \"The yellow page, see #533.\"", "js", 0),
            ("<p style=\"color: #abc\">see <a href=\"#add\">", "html", 1),
            ("<p style=\"color: white\">white, in: red", "html", 1),
        ] {
            assert_eq!(colours(text, ext).len(), n, "{text}");
        }
    }

    #[test]
    fn the_example_is_the_one_that_is_compiled() {
        let book = Path::new(env!("CARGO_MANIFEST_DIR"));
        let text = book.join("reference/getting-started.md");
        let code = book.join("../examples/getting_started.rs");
        assert!(
            fs::read_to_string(text)
                .unwrap()
                .contains(&fs::read_to_string(code).unwrap())
        );
    }
}
