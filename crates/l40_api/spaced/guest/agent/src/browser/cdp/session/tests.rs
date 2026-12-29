use pplx_space_spaced_guest_ui_model::ToolErrorCode;

use super::*;

fn page(context: &str, target: &str) -> Target {
    Target {
        target_id: target.into(),
        browser_context_id: Some(context.into()),
        target_type: "page".into(),
        url: "about:blank".into(),
        title: String::new(),
    }
}

#[test]
fn browser_identifiers_accept_only_bounded_ascii_tokens() {
    for good in ["a", "ctx-1", "page_2", &"a".repeat(128)] {
        validate_identifier(good).unwrap_or_else(|_| panic!("accepted {good}"));
    }
    for bad in ["", "a/b", "a.b", "a b", &"a".repeat(129)] {
        let error = validate_identifier(bad).unwrap_err();
        assert_eq!(error.code, ToolErrorCode::InvalidInput, "{bad}");
    }
}

#[test]
fn missing_context_or_page_is_session_expired() {
    let targets = [page("ctx-a", "page-a")];

    let missing_context = find_target(&targets, "ctx-b", None).unwrap_err();
    assert_eq!(missing_context.code, ToolErrorCode::SessionExpired);

    let missing_page = find_target(&targets, "ctx-a", Some("page-b")).unwrap_err();
    assert_eq!(missing_page.code, ToolErrorCode::SessionExpired);

    let found = find_target(&targets, "ctx-a", Some("page-a")).unwrap();
    assert_eq!(found.context, "ctx-a");
    assert_eq!(found.target, "page-a");
}

#[test]
fn invalid_page_id_is_rejected_before_lookup() {
    let targets = [page("ctx-a", "page-a")];
    let error = find_target(&targets, "ctx-a", Some("page/a")).unwrap_err();
    assert_eq!(error.code, ToolErrorCode::InvalidInput);
}
