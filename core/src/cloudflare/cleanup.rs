//! Teardown uses the recorded ID. Names and mutable environment files cannot identify a tunnel.
use super::CloudflareClient;
use crate::{Error, Result};
use reqwest::{Method, StatusCode};
use serde_json::Value;

type Reply = (StatusCode, Value);

// Keep provider responses (including echoed credentials) out of errors, warnings and the registry.
trait CleanupApi {
    fn request(&self, method: Method, path: &str, query: &[(&str, &str)]) -> Result<Reply>;
}

impl CleanupApi for CloudflareClient {
    fn request(&self, method: Method, path: &str, query: &[(&str, &str)]) -> Result<Reply> {
        let mut request = self
            .http
            .request(method, format!("{}{}", self.api_base, path));
        if !query.is_empty() {
            request = request.query(query);
        }
        let response = request.send().map_err(|_| {
            Error::validation("Cloudflare transport failed. Check connectivity and retry")
        })?;
        let status = response.status();
        // A 404 alone does not prove absence. Verify it through a successful scoped lookup.
        let body = response.json().unwrap_or(Value::Null);
        Ok((status, body))
    }
}

fn segment(value: &str) -> Result<&str> {
    if value.is_empty() || !super::is_valid_cloudflare_account_id(value) {
        return Err(Error::validation(
            "Missing or invalid Cloudflare resource ID. Restore the recorded descriptor",
        ));
    }
    Ok(value)
}

fn confirmed((status, body): Reply) -> Result<Value> {
    if status == StatusCode::OK
        && body["success"] == true
        && !body["result"].is_null()
        && body
            .get("errors")
            .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty))
    {
        return Ok(body);
    }
    Err(Error::validation(format!(
        "Cloudflare did not confirm cleanup (HTTP {}). Check permissions and retry",
        status.as_u16()
    )))
}

/// A single complete page is the only basis for inferring absence or a unique identity.
pub(super) fn validate_page(info: &Value, len: usize) -> Result<()> {
    let count = len as u64;
    if info["page"].as_u64() != Some(1)
        || info["total_pages"].as_u64() != Some(1)
        || info["count"].as_u64() != Some(count)
        || info["total_count"].as_u64() != Some(count)
        || !info["per_page"]
            .as_u64()
            .is_some_and(|size| size > 0 && size >= count)
        || info.get("has_more").is_some_and(|v| v != false)
        || ["cursor", "cursors", "next", "next_cursor", "next_page"]
            .iter()
            .any(|key| !info[*key].is_null())
    {
        return Err(Error::validation(
            "Missing, malformed or partial Cloudflare page. Verify ownership before retrying",
        ));
    }
    Ok(())
}

fn rows(body: &Value) -> Result<&[Value]> {
    let list = body["result"]
        .as_array()
        .ok_or_else(|| Error::validation("Invalid Cloudflare lookup result"))?;
    validate_page(&body["result_info"], list.len())?;
    Ok(list)
}

/// Non-secret provider IDs captured together before provisioning, never taken from a retry.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CloudflareScope {
    pub account_id: String,
    pub zone_id: String,
}

fn belongs_to_zone(hostname: &str, zone: &str) -> bool {
    let host = hostname.trim_end_matches('.').to_ascii_lowercase();
    let zone = zone.trim_end_matches('.').to_ascii_lowercase();
    !zone.is_empty() && (host == zone || host.ends_with(&format!(".{zone}")))
}

fn provision_scope(
    api: &impl CleanupApi,
    account: &str,
    hostname: &str,
    zone: &str,
) -> Result<CloudflareScope> {
    segment(account)?;
    if !belongs_to_zone(hostname, zone) {
        return Err(Error::validation(
            "Feature hostname is outside the configured Cloudflare zone",
        ));
    }
    let response = confirmed(api.request(Method::GET, "/zones", &[("name", zone)])?)?;
    let [entry] = rows(&response)? else {
        return Err(Error::validation(
            "DNS zone missing or ambiguous. Restore zone access and retry",
        ));
    };
    if !same_name(&entry["name"], zone) || entry["account"]["id"] != account {
        return Err(Error::validation(
            "DNS zone ownership does not match the Cloudflare account",
        ));
    }
    Ok(CloudflareScope {
        account_id: account.into(),
        zone_id: segment(entry["id"].as_str().unwrap_or_default())?.into(),
    })
}

fn verify_scope(
    api: &impl CleanupApi,
    account: &str,
    hostname: &str,
    scope: &CloudflareScope,
) -> Result<()> {
    if segment(account)? != scope.account_id {
        return Err(Error::validation(
            "Cloudflare account changed. Restore the original account before retrying",
        ));
    }
    let path = format!("/zones/{}", segment(&scope.zone_id)?);
    let body = confirmed(api.request(Method::GET, &path, &[])?)?;
    let zone = &body["result"];
    if zone["id"] != scope.zone_id
        || zone["account"]["id"] != scope.account_id
        || !belongs_to_zone(hostname, zone["name"].as_str().unwrap_or_default())
    {
        return Err(Error::validation("Recorded Cloudflare zone or account ownership cannot be verified. No deletion attempted"));
    }
    Ok(())
}

fn active_connector(response: &Reply) -> bool {
    matches!(response.0.as_u16(), 400 | 409)
        && response.1["success"] == false
        && response.1["errors"].as_array().is_some_and(|errors| {
            errors.len() == 1
                && errors[0]["code"] == 1022
                && errors[0]["message"].as_str().is_some_and(|s| {
                    let text = s.to_ascii_lowercase();
                    text.starts_with("active connectors prevent deletion")
                        || text
                            .starts_with("cannot delete tunnel while there are active connections")
                })
        })
}

fn remove_tunnel(
    api: &impl CleanupApi,
    account: &str,
    id: &str,
    stop_owned: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let collection = format!("/accounts/{}/cfd_tunnel", segment(account)?);
    let path = format!("{collection}/{}", segment(id)?);
    let mut response = api.request(Method::DELETE, &path, &[])?;
    // Never stop a service for an auth failure, generic conflict, transport error or unknown reply.
    if active_connector(&response) {
        stop_owned()?;
        response = api.request(Method::DELETE, &path, &[])?;
        if active_connector(&response) {
            return Err(Error::validation("An active connector still prevents deletion. Check other tunnel connections and retry"));
        }
    }
    if response.0 == StatusCode::NOT_FOUND {
        let lookup = confirmed(api.request(
            Method::GET,
            &collection,
            &[("uuid", id), ("is_deleted", "false")],
        )?)?;
        if rows(&lookup)?.is_empty() {
            return Ok(());
        }
        return Err(Error::validation(
            "Tunnel absence not confirmed. Check the recorded account and retry",
        ));
    }
    let result = confirmed(response)?;
    if result["result"]["id"] != id {
        return Err(Error::validation(
            "Tunnel deletion did not confirm the recorded ID",
        ));
    }
    Ok(())
}

fn same_name(value: &Value, name: &str) -> bool {
    value.as_str().is_some_and(|s| {
        s.trim_end_matches('.')
            .eq_ignore_ascii_case(name.trim_end_matches('.'))
    })
}

fn remove_dns(api: &impl CleanupApi, hostname: &str, zone_id: &str, id: &str) -> Result<bool> {
    let target = format!("{}.cfargotunnel.com", segment(id)?);
    let host = hostname.trim_end_matches('.').to_ascii_lowercase();
    let zone_id = segment(zone_id)?;
    let path = format!("/zones/{zone_id}/dns_records");
    let matches = |record: &Value| {
        same_name(&record["name"], &host)
            && record["type"] == "CNAME"
            && same_name(&record["content"], &target)
    };
    let find = || -> Result<Option<String>> {
        let response = confirmed(api.request(Method::GET, &path, &[("name", &host)])?)?;
        let mut owned = None;
        for record in rows(&response)? {
            if !same_name(&record["name"], &host)
                || !record["type"].is_string()
                || (record["type"] == "CNAME" && !record["content"].is_string())
            {
                return Err(Error::validation(
                    "Cannot verify Cloudflare DNS record ownership",
                ));
            }
            if matches(record) {
                if owned.is_some() {
                    return Err(Error::validation(
                        "Multiple matching CNAMEs. Check DNS ownership before retrying",
                    ));
                }
                owned = Some(segment(record["id"].as_str().unwrap_or_default())?.to_owned());
            }
        }
        Ok(owned)
    };
    let Some(record_id) = find()? else {
        return Ok(false);
    };
    let exact = format!("{path}/{record_id}");
    // Re-read by immutable ID immediately before deleting. A reassigned CNAME is no longer ours.
    let current = api.request(Method::GET, &exact, &[])?;
    if current.0 != StatusCode::NOT_FOUND {
        let record = confirmed(current)?;
        if record["result"]["id"] != record_id || !matches(&record["result"]) {
            return Err(Error::validation(
                "DNS target changed. Left the record untouched. Check it and retry",
            ));
        }
        let reply = api.request(Method::DELETE, &exact, &[])?;
        if reply.0 != StatusCode::NOT_FOUND {
            let result = confirmed(reply)?;
            if result["result"]["id"] != record_id {
                return Err(Error::validation(
                    "DNS deletion did not confirm the expected record ID",
                ));
            }
            return Ok(true);
        }
    }
    if find()?.is_some() {
        return Err(Error::validation(
            "Cloudflare has not confirmed DNS absence. Retry cleanup",
        ));
    }
    Ok(false)
}

fn cleanup(
    api: &impl CleanupApi,
    account: &str,
    id: &str,
    hostname: &str,
    scope: &CloudflareScope,
    stop_owned: impl FnOnce() -> Result<()>,
) -> Result<()> {
    segment(id)?;
    verify_scope(api, account, hostname, scope)?;
    // Preserve both outcomes, including partial cleanup. A retry can confirm either missing object.
    let mut failures = Vec::new();
    if let Err(err) = remove_tunnel(api, account, id, stop_owned) {
        failures.push(format!("Tunnel deletion failed: {err}"));
    }
    if let Err(err) = remove_dns(api, hostname, &scope.zone_id, id) {
        failures.push(format!("DNS cleanup failed: {err}"));
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(Error::validation(failures.join(". ")))
    }
}

impl CloudflareClient {
    pub(crate) fn feature_scope(&self, hostname: &str, zone: &str) -> Result<CloudflareScope> {
        provision_scope(self, &self.account_id, hostname, zone)
    }

    pub(crate) fn cleanup_feature_tunnel(
        &self,
        id: &str,
        hostname: &str,
        scope: &CloudflareScope,
        stop_owned: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        cleanup(self, &self.account_id, id, hostname, scope, stop_owned)
    }

    /// Delete by exact ID. No local connector may be stopped without worktree ownership.
    pub fn delete_tunnel(&self, id: &str) -> Result<()> {
        remove_tunnel(self, &self.account_id, id, || {
            Err(Error::validation(
                "Active connector. Stop the verified owner and retry",
            ))
        })
    }

    /// Remove only the CNAME that still points to this exact tunnel.
    pub fn delete_tunnel_dns(
        &self,
        hostname: &str,
        scope: &CloudflareScope,
        id: &str,
    ) -> Result<bool> {
        verify_scope(self, &self.account_id, hostname, scope)?;
        remove_dns(self, hostname, &scope.zone_id, id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::{Cell, RefCell};

    const T: &str = "/accounts/acct/cfd_tunnel/abc";
    const Z: &str = "/zones/zone";
    const D: &str = "/zones/zone/dns_records";
    const R: &str = "/zones/zone/dns_records/rec";
    const HOST: &str = "a.example.com";
    const ZONE: &str = "example.com";
    const TARGET: &str = "abc.cfargotunnel.com";

    // No server, socket, environment override or fallback to a real endpoint.
    type Step = (Method, &'static str, Result<Reply>);
    struct Fake(RefCell<std::collections::VecDeque<Step>>);
    impl CleanupApi for Fake {
        fn request(&self, method: Method, path: &str, query: &[(&str, &str)]) -> Result<Reply> {
            let (expected, url, reply) =
                self.0.borrow_mut().pop_front().expect("unexpected request");
            assert_eq!((method, path), (expected, url));
            match path {
                "/zones" => assert_eq!(query, &[("name", ZONE)]),
                D => assert_eq!(query, &[("name", HOST)]),
                "/accounts/acct/cfd_tunnel" => {
                    assert_eq!(query, &[("uuid", "abc"), ("is_deleted", "false")])
                }
                _ => assert!(query.is_empty()),
            }
            reply
        }
    }
    fn ok(result: Value) -> Result<Reply> {
        let n = result.as_array().map_or(0, Vec::len);
        Ok((
            StatusCode::OK,
            json!({"success":true,"result":result,"result_info":{"page":1,"per_page":20,"count":n,"total_count":n,"total_pages":1}}),
        ))
    }
    fn refused(status: StatusCode) -> Result<Reply> {
        Ok((
            status,
            json!({"success":false,"errors":[{"code":1022,"message":"active connectors prevent deletion SYNTHETIC_DO_NOT_PRINT"}]}),
        ))
    }
    fn zone() -> Step {
        (
            Method::GET,
            Z,
            ok(json!({"name":ZONE,"id":"zone","account":{"id":"acct"}})),
        )
    }
    fn scope() -> CloudflareScope {
        CloudflareScope {
            account_id: "acct".into(),
            zone_id: "zone".into(),
        }
    }
    fn owned() -> Value {
        json!({"id":"rec","name":HOST,"type":"CNAME","content":TARGET})
    }
    fn run(steps: Vec<Step>, stop: impl FnOnce() -> Result<()>) -> Result<()> {
        let mut steps: std::collections::VecDeque<Step> = steps.into();
        steps.push_front(zone());
        let api = Fake(RefCell::new(steps));
        let result = cleanup(&api, "acct", "abc", HOST, &scope(), stop);
        assert!(api.0.borrow().is_empty());
        assert!(!format!("{result:?}").contains("SYNTHETIC_DO_NOT_PRINT"));
        result
    }
    #[test]
    fn cleanup_matrix_keeps_both_partial_failures() {
        for (t, d) in [(true, true), (true, false), (false, true), (false, false)] {
            let result = run(
                vec![
                    (
                        Method::DELETE,
                        T,
                        if t {
                            ok(json!({"id":"abc"}))
                        } else {
                            refused(StatusCode::FORBIDDEN)
                        },
                    ),
                    (Method::GET, D, ok(json!([owned()]))),
                    (Method::GET, R, ok(owned())),
                    (
                        Method::DELETE,
                        R,
                        if d {
                            ok(json!({"id":"rec"}))
                        } else {
                            refused(StatusCode::FORBIDDEN)
                        },
                    ),
                ],
                || panic!("permission failures must never stop a connector"),
            );
            assert_eq!(result.is_ok(), t && d);
            if let Err(e) = result {
                assert_eq!(e.to_string().contains("Tunnel deletion failed"), !t);
                assert_eq!(e.to_string().contains("DNS cleanup failed"), !d);
            }
        }
    }
    #[test]
    fn active_connector_only_one_stop_and_one_retry() {
        for retry in [true, false] {
            let stops = Cell::new(0);
            let result = run(
                vec![
                    (Method::DELETE, T, refused(StatusCode::CONFLICT)),
                    (
                        Method::DELETE,
                        T,
                        if retry {
                            ok(json!({"id":"abc"}))
                        } else {
                            refused(StatusCode::CONFLICT)
                        },
                    ),
                    (Method::GET, D, ok(json!([]))),
                ],
                || {
                    stops.set(stops.get() + 1);
                    Ok(())
                },
            );
            assert_eq!(stops.get(), 1);
            assert_eq!(result.is_ok(), retry);
        }
        let err = run(
            vec![
                (Method::DELETE, T, refused(StatusCode::CONFLICT)),
                (Method::GET, D, ok(json!([]))),
            ],
            || Err(Error::validation("unverified owner")),
        )
        .unwrap_err();
        assert!(err.to_string().contains("unverified owner"));
    }
    #[test]
    fn unverified_absence_is_an_error() {
        for absent in [true, false] {
            let result = run(
                vec![
                    (Method::DELETE, T, refused(StatusCode::NOT_FOUND)),
                    (
                        Method::GET,
                        "/accounts/acct/cfd_tunnel",
                        if absent {
                            ok(json!([]))
                        } else {
                            refused(StatusCode::FORBIDDEN)
                        },
                    ),
                    (Method::GET, D, ok(json!([owned()]))),
                    (Method::GET, R, ok(owned())),
                    (Method::DELETE, R, refused(StatusCode::NOT_FOUND)),
                    (
                        Method::GET,
                        D,
                        if absent {
                            ok(json!([]))
                        } else {
                            ok(json!([owned()]))
                        },
                    ),
                ],
                || panic!(),
            );
            assert_eq!(result.is_ok(), absent);
        }
    }
    #[test]
    fn guard_unrelated_and_retargeted_records() {
        let unrelated = json!({"id":"other","name":HOST,"type":"TXT","content":TARGET});
        let moved = json!({"content":"new.cfargotunnel.com","id":"rec","name":HOST,"type":"CNAME"});
        run(
            vec![
                (Method::DELETE, T, ok(json!({"id":"abc"}))),
                (Method::GET, D, ok(json!([unrelated, moved]))),
            ],
            || panic!(),
        )
        .unwrap();
        let change = run(
            vec![
                (Method::DELETE, T, ok(json!({"id":"abc"}))),
                (Method::GET, D, ok(json!([owned()]))),
                (Method::GET, R, ok(moved)),
            ],
            || panic!(),
        )
        .unwrap_err();
        assert!(change.to_string().contains("target changed"));
    }
    #[test]
    fn independent_transport_failures_are_not_success() {
        for reply in [
            ok(Value::Null),
            refused(StatusCode::UNAUTHORIZED),
            Err(Error::validation("DNS transport")),
        ] {
            let failure = run(
                vec![
                    (
                        Method::DELETE,
                        T,
                        Err(Error::validation("transport failed")),
                    ),
                    (Method::GET, D, reply),
                ],
                || panic!(),
            )
            .unwrap_err();
            assert!(failure.to_string().contains("transport failed"));
            assert!(failure.to_string().contains("DNS cleanup failed"));
        }
    }
    #[test]
    fn ambiguous_provider_replies_never_authorize_a_stop_or_success() {
        for reply in [
            Ok((
                StatusCode::CONFLICT,
                json!({"success":false,"errors":[{"code":1022,"message":"inactive connector"}]}),
            )),
            Ok((
                StatusCode::ACCEPTED,
                json!({"success":true,"result":{"id":"abc"}}),
            )),
            ok(json!({"id":"different"})),
            ok(json!({})),
        ] {
            assert!(run(
                vec![(Method::DELETE, T, reply), (Method::GET, D, ok(json!([])))],
                || panic!()
            )
            .is_err());
        }
    }
    #[test]
    fn malformed_or_partial_dns_cannot_confirm_absence() {
        for reply in [
            ok(json!([{"id":"rec","content":TARGET}])),
            ok(json!([owned(), owned()])),
            Ok((
                StatusCode::OK,
                json!({"success":true,"result":[],"result_info":{"total_pages":2}}),
            )),
        ] {
            assert!(run(
                vec![
                    (Method::DELETE, T, ok(json!({"id":"abc"}))),
                    (Method::GET, D, reply)
                ],
                || panic!()
            )
            .is_err());
        }
    }
    #[test]
    fn missing_identity_issues_no_request() {
        let api = Fake(RefCell::new(Default::default()));
        for id in ["", "../wrong", "slash/id"] {
            assert!(cleanup(&api, "acct", id, HOST, &scope(), || panic!()).is_err());
        }
    }

    #[test]
    fn incomplete_or_contradictory_pagination_is_never_authoritative() {
        for count in [0, 1] {
            let full =
                json!({"page":1,"per_page":20,"count":count,"total_count":count,"total_pages":1});
            validate_page(&full, count).unwrap();
            for field in ["page", "per_page", "count", "total_count", "total_pages"] {
                let mut broken = full.clone();
                broken.as_object_mut().unwrap().remove(field);
                assert!(validate_page(&broken, count).is_err());
                broken[field] = json!(full[field].to_string());
                assert!(validate_page(&broken, count).is_err());
            }
            for (field, value) in [
                ("page", 2),
                ("per_page", 0),
                ("count", 2),
                ("total_count", 2),
                ("total_pages", 2),
                ("next_page", 2),
                ("cursor", 1),
                ("next_cursor", 1),
                ("cursors", 1),
                ("has_more", 1),
                ("next", 2),
            ] {
                let mut broken = full.clone();
                broken[field] = json!(value);
                assert!(validate_page(&broken, count).is_err(), "{broken}");
            }
        }
    }

    #[test]
    fn original_account_and_zone_are_required_before_any_delete() {
        let no_calls = Fake(RefCell::new(Default::default()));
        assert!(cleanup(&no_calls, "other", "abc", HOST, &scope(), || panic!()).is_err());
        let mut missing = scope();
        missing.zone_id.clear();
        assert!(cleanup(&no_calls, "acct", "abc", HOST, &missing, || panic!()).is_err());
        for reply in [
            refused(StatusCode::NOT_FOUND),
            ok(json!({"id":"other","name":ZONE,"account":{"id":"acct"}})),
            ok(json!({"id":"zone","name":ZONE,"account":{"id":"other"}})),
            ok(json!({"id":"zone","name":"other.com","account":{"id":"acct"}})),
            ok(json!({"id":"zone","name":ZONE})),
        ] {
            let api = Fake(RefCell::new(vec![(Method::GET, Z, reply)].into()));
            assert!(cleanup(&api, "acct", "abc", HOST, &scope(), || panic!()).is_err());
            assert!(api.0.borrow().is_empty());
        }
    }

    #[test]
    fn provisioning_binds_one_complete_zone_on_the_intended_account() {
        let exact = json!({"id":"zone","name":ZONE,"account":{"id":"acct"}});
        let lookup = |reply| {
            let api = Fake(RefCell::new(vec![(Method::GET, "/zones", reply)].into()));
            provision_scope(&api, "acct", HOST, ZONE)
        };
        assert_eq!(lookup(ok(json!([exact]))).unwrap(), scope());
        for reply in [
            ok(json!([])),
            ok(json!([exact, exact])),
            ok(json!([{"id":"zone"}])),
            ok(json!([{"id":"zone","name":ZONE,"account":{"id":"other"}}])),
            Ok((StatusCode::OK, json!({"success":true,"result":[exact]}))),
        ] {
            assert!(lookup(reply).is_err());
        }
    }

    #[test]
    fn astra_404_and_malformed_empty_page_never_certifies_absence() {
        let empty = Ok((
            StatusCode::OK,
            json!({"success":true,"result":[],"result_info":{
                "page":2,"count":1,"total_count":"1","total_pages":"2"
            }}),
        ));
        let result = run(
            vec![
                (Method::DELETE, T, refused(StatusCode::NOT_FOUND)),
                (Method::GET, "/accounts/acct/cfd_tunnel", empty),
                (Method::GET, D, ok(json!([]))),
            ],
            || panic!(),
        );
        assert!(result.is_err(), "malformed empty page certified deletion");
        let empty = Ok((
            StatusCode::OK,
            json!({"success":true,"result":[],"result_info":{
                "page":2,"count":1,"total_count":"1","total_pages":"2"
            }}),
        ));
        let result = run(
            vec![
                (Method::DELETE, T, ok(json!({"id":"abc"}))),
                (Method::GET, D, ok(json!([owned()]))),
                (Method::GET, R, ok(owned())),
                (Method::DELETE, R, refused(StatusCode::NOT_FOUND)),
                (Method::GET, D, empty),
            ],
            || panic!(),
        );
        assert!(
            result.is_err(),
            "malformed empty page certified DNS deletion"
        );
    }
}
