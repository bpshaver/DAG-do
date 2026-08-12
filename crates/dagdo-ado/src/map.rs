//! Turning Azure DevOps JSON into [`RemoteItem`]s.
//!
//! Split out from the transport so the mapping can be tested against captured
//! responses, without a token or a network.

use dagdo_config::StateMap;
use dagdo_sync::RemoteItem;

/// Parent link: "my parent is …".
const PARENT: &str = "System.LinkTypes.Hierarchy-Reverse";
/// Predecessor link: "this must finish before me".
const PREDECESSOR: &str = "System.LinkTypes.Dependency-Reverse";

/// Read a `workitemsbatch` response.
pub fn parse_batch(
    response: &serde_json::Value,
    states: &StateMap,
    title_prefix: &str,
    // `https://dev.azure.com/{org}/{project}`, or empty for no links.
    browse_base: &str,
) -> Vec<RemoteItem> {
    response["value"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| work_item_from_json(item, states, title_prefix, browse_base))
                .collect()
        })
        .unwrap_or_default()
}

/// The browser URL for a work item.
///
/// Preferring what the server says would be better, but `workitemsbatch`
/// returns an empty `_links` and the single-item endpoint offers only API
/// hrefs — neither gives a page a person can open. So it is assembled from the
/// documented form, and a server-supplied `_links.html` is still honoured first
/// in case an on-premises install provides one.
///
/// Only ever `https`. The rest of the app trusts this enough to hand to the OS,
/// and that trust must not extend to whatever a tracker puts in a JSON field.
fn html_link(item: &serde_json::Value, browse_base: &str, key: &str) -> Option<String> {
    if let Some(href) = item["_links"]["html"]["href"].as_str()
        && href.starts_with("https://")
    {
        return Some(href.to_string());
    }
    (!browse_base.is_empty()).then(|| format!("{browse_base}/_workitems/edit/{key}"))
}

/// Read one work item.
pub fn work_item_from_json(
    item: &serde_json::Value,
    states: &StateMap,
    title_prefix: &str,
    browse_base: &str,
) -> Option<RemoteItem> {
    let id = item["id"].as_u64()?;
    let key = id.to_string();
    let fields = &item["fields"];

    let mut parent = None;
    let mut blockers = Vec::new();

    for relation in item["relations"].as_array().into_iter().flatten() {
        let Some(rel) = relation["rel"].as_str() else {
            continue;
        };
        // `Related` links are the most common kind and carry no direction, so
        // they are deliberately ignored: importing one as containment or as a
        // dependency would invent a direction the tracker never stated. Adding
        // that structure is the user's job.
        let Some(target) = relation["url"].as_str().and_then(target_id) else {
            continue;
        };
        match rel {
            PARENT => parent = Some(target),
            PREDECESSOR => blockers.push(target),
            _ => {}
        }
    }

    let state = fields["System.State"].as_str().unwrap_or("");
    // Before the struct literal, which moves `key` into its own field.
    let url = html_link(item, browse_base, &key);

    Some(RemoteItem {
        title: dagdo_sync::prefixed(
            title_prefix,
            &key,
            fields["System.Title"].as_str().unwrap_or("(untitled)"),
        ),
        key,
        notes: fields["System.Description"]
            .as_str()
            .map(strip_html)
            .unwrap_or_default(),
        status: states.status_of(state),
        parent,
        blockers,
        url,
        skip_if_new: states.is_ignored(state),
    })
}

/// Work item id from the end of a relation URL.
fn target_id(url: &str) -> Option<String> {
    let last = url.rsplit('/').next()?;
    last.parse::<u64>().ok().map(|id| id.to_string())
}

/// Descriptions come back as HTML. Tags are dropped rather than rendered —
/// notes are plain text here, and raw markup would be worse than none.
fn strip_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    const BROWSE: &str = "https://dev.azure.com/Org/Proj";

    use super::*;
    use dagdo_model::Status;

    /// Shaped like a real `workitemsbatch` response, including the link kinds
    /// actually present in the Compilation Agent Team area.
    fn response() -> serde_json::Value {
        serde_json::json!({
            "count": 3,
            "value": [
                {
                    "id": 81,
                    "fields": {
                        "System.Title": "Generated code exports to GitLab",
                        "System.State": "Closed",
                        "System.WorkItemType": "User Story",
                        "System.Description": "<div>Export <b>code</b>&nbsp;to GitLab</div>"
                    },
                    "relations": [
                        { "rel": "System.LinkTypes.Hierarchy-Forward",
                          "url": "https://dev.azure.com/o/_apis/wit/workItems/83" },
                        { "rel": "System.LinkTypes.Related",
                          "url": "https://dev.azure.com/o/_apis/wit/workItems/94" },
                        { "rel": "ArtifactLink",
                          "url": "vstfs:///Git/PullRequestId/abc%2Fdef%2F12" }
                    ]
                },
                {
                    "id": 83,
                    "fields": {
                        "System.Title": "Set up local Gitlab instance",
                        "System.State": "New"
                    },
                    "relations": [
                        { "rel": "System.LinkTypes.Hierarchy-Reverse",
                          "url": "https://dev.azure.com/o/_apis/wit/workItems/81" },
                        { "rel": "System.LinkTypes.Dependency-Reverse",
                          "url": "https://dev.azure.com/o/_apis/wit/workItems/81" }
                    ]
                },
                {
                    "id": 84,
                    "fields": { "System.Title": "No relations at all", "System.State": "Active" }
                }
            ]
        })
    }

    fn parsed() -> Vec<RemoteItem> {
        parse_batch(&response(), &StateMap::default(), "ADO #{key}", BROWSE)
    }

    #[test]
    fn every_item_in_the_batch_is_read() {
        assert_eq!(parsed().len(), 3);
    }

    #[test]
    fn states_become_statuses() {
        let items = parsed();
        assert_eq!(items[0].status, Status::Done, "Closed");
        assert_eq!(items[1].status, Status::Open, "New");
        assert_eq!(items[2].status, Status::Open, "Active");
    }

    #[test]
    fn a_parent_link_is_read_and_its_mirror_ignored() {
        // Both ends of a hierarchy appear in the data. Only the Reverse end
        // means "my parent is"; treating Forward the same way would give a task
        // its own child as a parent.
        let items = parsed();
        assert_eq!(items[0].parent, None, "#81 only has the Forward end");
        assert_eq!(items[1].parent, Some("81".to_string()));
    }

    #[test]
    fn a_predecessor_becomes_a_blocker() {
        assert_eq!(parsed()[1].blockers, vec!["81".to_string()]);
    }

    #[test]
    fn related_links_are_ignored() {
        // 45 of the 68 real links in the area are Related, and they carry no
        // direction — importing them would invent structure.
        let items = parsed();
        assert!(items[0].blockers.is_empty());
        assert_eq!(items[0].parent, None);
    }

    #[test]
    fn artifact_links_do_not_become_structure() {
        // Their URLs are vstfs: refs, not work item ids.
        assert!(parsed()[0].blockers.is_empty());
    }

    #[test]
    fn an_item_with_no_relations_is_fine() {
        let item = &parsed()[2];
        assert_eq!(item.parent, None);
        assert!(item.blockers.is_empty());
    }

    #[test]
    fn titles_carry_the_work_item_number() {
        let items = parsed();
        assert_eq!(items[0].title, "ADO #81 Generated code exports to GitLab");
        assert_eq!(items[1].title, "ADO #83 Set up local Gitlab instance");
    }

    #[test]
    fn descriptions_are_reduced_to_plain_text() {
        assert_eq!(parsed()[0].notes, "Export code to GitLab");
    }

    #[test]
    fn a_missing_description_is_empty_not_absent() {
        assert_eq!(parsed()[1].notes, "");
    }

    #[test]
    fn an_untitled_item_still_parses() {
        let item = work_item_from_json(
            &serde_json::json!({ "id": 9, "fields": {} }),
            &StateMap::default(),
            "",
            BROWSE,
        )
        .unwrap();
        assert_eq!(item.title, "(untitled)");
        assert_eq!(item.status, Status::Open);
    }

    #[test]
    fn an_item_without_an_id_is_skipped_rather_than_guessed_at() {
        assert!(
            work_item_from_json(&serde_json::json!({ "fields": {} }), &StateMap::default(), "", BROWSE)
                .is_none()
        );
    }

    #[test]
    fn an_empty_response_yields_nothing() {
        let states = StateMap::default();
        assert!(parse_batch(&serde_json::json!({ "count": 0, "value": [] }), &states, "", BROWSE).is_empty());
        assert!(parse_batch(&serde_json::json!({}), &states, "", BROWSE).is_empty());
    }
}

#[cfg(test)]
mod links {
    use super::*;

    fn parse(item: serde_json::Value, browse: &str) -> Option<String> {
        work_item_from_json(&item, &StateMap::default(), "", browse)?.url
    }

    #[test]
    fn a_work_item_gets_a_page_a_person_can_open() {
        // Not the `_apis` URL the response carries — that is JSON, not a page.
        let url = parse(serde_json::json!({ "id": 467, "fields": {} }), "https://dev.azure.com/Org/Proj");
        assert_eq!(
            url.as_deref(),
            Some("https://dev.azure.com/Org/Proj/_workitems/edit/467")
        );
    }

    #[test]
    fn a_link_the_server_supplies_wins_over_the_assembled_one() {
        // `workitemsbatch` returns an empty `_links` today; an on-premises
        // install that fills it in knows its own address better than we do.
        let url = parse(
            serde_json::json!({
                "id": 467,
                "fields": {},
                "_links": { "html": { "href": "https://tfs.internal/wi/467" } },
            }),
            "https://dev.azure.com/Org/Proj",
        );
        assert_eq!(url.as_deref(), Some("https://tfs.internal/wi/467"));
    }

    #[test]
    fn a_server_link_that_is_not_https_is_ignored() {
        let url = parse(
            serde_json::json!({
                "id": 467,
                "fields": {},
                "_links": { "html": { "href": "javascript:alert(1)" } },
            }),
            "https://dev.azure.com/Org/Proj",
        );
        // Falls back to the assembled one rather than passing that along.
        assert_eq!(
            url.as_deref(),
            Some("https://dev.azure.com/Org/Proj/_workitems/edit/467")
        );
    }

    #[test]
    fn no_base_means_no_link_rather_than_a_broken_one() {
        assert_eq!(parse(serde_json::json!({ "id": 467, "fields": {} }), ""), None);
    }
}
