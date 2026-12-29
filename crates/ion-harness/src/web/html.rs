use std::rc::Rc;

use html2text::{Element, Handle, RcDom};
use url::Url;

use super::{ToolError, failed, fetch::MAX_BODY};

pub(super) fn extract(
    bytes: &[u8],
    url: &Url,
    readable: bool,
    plain: bool,
) -> Result<String, ToolError> {
    let renderer = if plain {
        html2text::config::plain_no_decorate()
    } else {
        html2text::config::plain()
    }
    .no_link_wrapping();
    let dom = renderer
        .parse_html(bytes)
        .map_err(|_| failed("Unreadable HTML"))?;
    let main = clean(&dom, url, readable);
    let render = |doc: &RcDom| {
        renderer
            .dom_to_render_tree(doc)
            .and_then(|tree| renderer.render_to_string(tree, 120))
    };
    if let Some(document) = main
        && let Ok(text) = render(&RcDom {
            document,
            ..Default::default()
        })
        && !text.trim().is_empty()
    {
        return Ok(text);
    }
    let text = render(&dom).map_err(|_| failed("Unreadable HTML"))?;
    if text.trim().is_empty() {
        return Err(failed("No readable content in HTML response"));
    }
    Ok(text)
}

fn clean(dom: &RcDom, url: &Url, readable: bool) -> Option<Handle> {
    let mut main = None;
    let mut base = None;
    let mut links = Vec::new();
    // Keep traversal off the call stack even for deeply nested markup.
    let mut pending = vec![dom.document.clone()];
    while let Some(node) = pending.pop() {
        let mut children = node.children.borrow_mut();
        children.retain(|child| {
            let Element { name, attrs, .. } = &child.data else {
                return true;
            };
            let attrs = attrs.borrow();
            let attr = |key: &str| {
                attrs
                    .iter()
                    .find(|a| &*a.name.local == key)
                    .map(|a| a.value.as_ref())
            };
            let role = attr("role");
            let tag = name.local.as_ref();
            if matches!(
                tag,
                "script" | "style" | "noscript" | "template" | "iframe" | "title"
            ) || (readable && (tag == "nav" || role == Some("navigation")))
                || attr("hidden").is_some()
                || attr("aria-hidden").is_some_and(|v| v.eq_ignore_ascii_case("true"))
            {
                return false;
            }
            if tag == "base" && base.is_none() {
                base = attr("href")
                    .and_then(|href| url.join(href).ok())
                    .filter(|url| super::public_url(url.as_str()).is_ok());
            }
            if tag == "a" {
                links.push(child.clone());
            }
            if readable && main.is_none() && (tag == "main" || role == Some("main")) {
                main = Some(child.clone());
            }
            if tag == "table" {
                keep_totals(child);
            }
            true
        });
        pending.extend(children.iter().rev().cloned());
    }
    resolve_links(links, base.as_ref().unwrap_or(url));
    main
}

fn resolve_links(links: Vec<Handle>, base: &Url) {
    // A long base repeated by thousands of short links must not multiply
    // the response budget. Leave the remaining references relative.
    let mut room = MAX_BODY;
    for link in links {
        if room == 0 {
            break;
        }
        if let Element { attrs, .. } = &link.data
            && let Some(href) = attrs
                .borrow_mut()
                .iter_mut()
                .find(|a| &*a.name.local == "href")
            && let Ok(target) = base.join(&href.value)
            && matches!(target.scheme(), "http" | "https")
        {
            let Some(left) = room.checked_sub(target.as_str().len()) else {
                break;
            };
            room = left;
            href.value = target.as_str().into();
        }
    }
}

// html2text 0.17 renders only thead and tbody row groups. Treat tfoot as
// another body so a table's totals stay attached to the correct columns.
fn keep_totals(table: &Handle) {
    let mut groups = table.children.borrow_mut();
    for group in groups.iter_mut() {
        if !matches!(&group.data, Element { name, .. } if &*name.local == "tfoot") {
            continue;
        }
        // Temporarily release the rows' weak parent links so the group can
        // be renamed in place without rebuilding its subtree.
        for child in group.children.borrow().iter() {
            child.parent.take();
        }
        if let Some(node) = Rc::get_mut(group)
            && let Element { name, .. } = &mut node.data
        {
            name.local = "tbody".into();
        }
        for child in group.children.borrow().iter() {
            child.parent.set(Some(Rc::downgrade(group)));
        }
    }
}
