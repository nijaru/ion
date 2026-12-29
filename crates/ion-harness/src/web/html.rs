use std::sync::LazyLock;

use dom_query::{Document, NodeData, NodeRef, Selection};
use regex::Regex;
use url::Url;

use super::{
    ToolError, failed,
    fetch::{Format, MAX_BODY},
    public_url,
    snapshot::{Extraction, Method, Warning, compact, needs_cleaning, sanitize},
};

pub(super) fn extract(
    source: String,
    url: &Url,
    readable: bool,
    format: Format,
) -> Result<Extraction, ToolError> {
    let dom = Document::from(source.as_str());
    let title = compact(&dom.select_single("title").text(), 500);
    if !readable && format == Format::Html {
        return Ok(Extraction {
            method: Method::Raw,
            title,
            content: source,
            sections: Vec::new(),
            warning: None,
        });
    }

    let base = dom
        .select_single("base[href]")
        .attr("href")
        .and_then(|href| url.join(&href).ok())
        .filter(|url| public_url(url.as_str()).is_ok());
    let (root, method) = select(&dom, readable)?;
    let visible = root.formatted_text();
    let warning = if readable {
        warning(&title, &visible, method).map(Warning::Notice)
    } else {
        None
    };
    if format != Format::Text {
        resolve_links(root, base.as_ref().unwrap_or(url));
    }
    let content = match format {
        Format::Text => visible.to_string(),
        Format::Html => root.inner_html().to_string(),
        Format::Markdown => markdown(root),
    };
    Ok(Extraction {
        method,
        title,
        content,
        sections: Vec::new(),
        warning,
    })
}

fn select(dom: &Document, readable: bool) -> Result<(NodeRef<'_>, Method), ToolError> {
    dom.select(
        "head, title, script, style, template, noscript, iframe, [hidden], [aria-hidden=true i]",
    )
    .remove();
    if readable {
        dom.select("nav, [role=navigation], body > footer").remove();
    }
    let empty = || failed("No readable content in HTML response");
    let body = *dom.select_single("body").get(0).ok_or_else(empty)?;
    // Carry candidates down to their first visible descendant. Empty app
    // mounts don't count, and nested candidates never rescan a subtree.
    let mut pending = vec![(body, None, None)];
    let (mut first_main, mut first_article, mut visible) = (None, None, false);
    while let Some((node, mut main, mut article)) = pending.pop() {
        if node.is_comment() {
            node.remove_from_parent();
            continue;
        }
        if node.is_text() {
            // Clean decoded text before choosing Markdown fences: stripping
            // a control can join two runs of backticks.
            node.update(|n| {
                if let NodeData::Text { contents } = &mut n.data
                    && contents.contains(needs_cleaning)
                {
                    *contents = sanitize(contents).into();
                }
            });
        }
        if readable && (node.has_name("main") || node.attr("role").as_deref() == Some("main")) {
            main.get_or_insert(node);
        }
        if readable && node.has_name("article") {
            article.get_or_insert(node);
        }
        if node.is_nonempty_text() || node.has_name("img") {
            visible = true;
            first_main = first_main.or(main);
            first_article = first_article.or(article);
        }
        pending.extend(node.children_it(true).map(|child| (child, main, article)));
    }
    if let Some(main) = first_main {
        Ok((main, Method::HtmlMain))
    } else if let Some(article) = first_article {
        Ok((article, Method::HtmlArticle))
    } else if visible {
        Ok((body, Method::HtmlBody))
    } else {
        Err(empty())
    }
}

fn resolve_links(root: NodeRef<'_>, base: &Url) {
    // A long base repeated by thousands of short links must not multiply
    // the response budget. Leave the remaining references relative.
    let mut room = MAX_BODY;
    for link in Selection::from(root).select("a[href], img[src]").nodes() {
        let key = if link.has_name("a") { "href" } else { "src" };
        if let Some(value) = link.attr(key)
            && let Ok(target) = base.join(&value)
            && matches!(target.scheme(), "http" | "https")
        {
            let Some(left) = room.checked_sub(target.as_str().len()) else {
                break;
            };
            room = left;
            link.set_attr(key, target.as_str());
        }
    }
}

fn markdown(root: NodeRef<'_>) -> String {
    for &pre in Selection::from(root).select("pre[class]").nodes() {
        // dom_query reads language-* on code and data-lang on pre. Prefer
        // the code hint when both elements supply a language.
        let code = pre.children_it(false).find(|n| n.has_name("code"));
        for node in code.into_iter().chain([pre]) {
            if let Some(class) = node.attr("class")
                && let Some(language) = class
                    .split_ascii_whitespace()
                    .find_map(|s| s.strip_prefix("language-"))
            {
                pre.set_attr("data-lang", language);
                break;
            }
        }
    }
    root.md(None).to_string()
}

fn warning(title: &str, visible: &str, method: Method) -> Option<&'static str> {
    static WALL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:#{1,6}\s*)?(?:403\s*[-:]?\s*)?(?:(?:access denied|forbidden|just a moment|attention required|",
            r"verify (?:that )?you(?: are|['’]re) (?:a human|human|not a robot)|checking your browser|",
            r"captcha|security verification|cloudflare (?:challenge|security check)|bot verification|",
            r"(?:sign in|log in|login|subscribe) to (?:continue|read|view|access)|login required)\b|",
            r"(?:sign in|log in|login)(?:$|\s*[-|:]|\n))"
        ))
        .unwrap_or_else(|_| unreachable!())
    });
    static SHELL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)(?:enable|turn on) javascript|javascript (?:is required|must be enabled)|requires javascript",
        )
        .unwrap_or_else(|_| unreachable!())
    });
    let text = visible.trim();
    if WALL.is_match(title) || WALL.is_match(text) {
        Some("Possible access wall or bot challenge; not source evidence.")
    } else if text.chars().take(600).count() < 600 && SHELL.is_match(text) {
        Some("Incomplete page; may require JavaScript.")
    } else if method == Method::HtmlBody {
        Some("No main article found; using cleaned page body as fallback.")
    } else {
        None
    }
}
