use crate::{Command, Env, auth, http};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{StatusCode, blocking::Client};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use url::Url;

pub struct Api {
    env: Env,
    client: Client,
    token: String,
}

impl Api {
    pub fn new(env: Env) -> Result<Self> {
        let client = http()?;
        let token = auth::access(&client, env, None)?;
        Ok(Self { client, env, token })
    }

    fn get(&mut self, url: &Url) -> Result<Value> {
        let send = |token: &str| {
            self.client
                .get(url.clone())
                .bearer_auth(token)
                .send()
                .map_err(|e| e.without_url())
                .context("Saxo request failed")
        };
        let mut res = send(&self.token)?;
        if res.status() == StatusCode::UNAUTHORIZED {
            self.token = auth::access(&self.client, self.env, Some(&self.token))?;
            res = send(&self.token)?;
        }
        let status = res.status();
        if !status.is_success() {
            let hint = match status {
                StatusCode::UNAUTHORIZED => self.env.login(),
                StatusCode::FORBIDDEN => "Check the app's read permissions",
                StatusCode::TOO_MANY_REQUESTS => "Rate limited. Retry later",
                _ if url.path().contains("/hist/") && self.env == Env::Sim => {
                    "Some history is unavailable in SIM. Check dates and permissions"
                }
                _ => "Check the request and account permissions",
            };
            bail!(
                "{} {} returned {status}. {hint}",
                self.env.name(),
                url.path()
            );
        }
        res.json()
            .map_err(|_| anyhow::anyhow!("Saxo returned invalid JSON for {}", url.path()))
    }

    pub fn query(&mut self, command: &Command) -> Result<Value> {
        query(self.env, command, |url| self.get(url))
    }
}

fn endpoint(env: Env, path: &str) -> Result<Url> {
    Ok(Url::parse(&format!("{}/{path}", env.api_url()))?)
}

fn query(env: Env, cmd: &Command, mut get: impl FnMut(&Url) -> Result<Value>) -> Result<Value> {
    let balances = endpoint(env, "port/v1/balances/me")?;
    let mut positions = endpoint(env, "port/v1/positions/me")?;
    positions
        .query_pairs_mut()
        .append_pair("FieldGroups", "PositionBase,PositionView,DisplayAndFormat");
    match cmd {
        Command::Accounts => pages(endpoint(env, "port/v1/accounts/me")?, get),
        Command::Balances => get(&balances),
        Command::Positions => pages(positions, get),
        Command::Portfolio => {
            let summary = get(&balances)?;
            let holdings = pages(positions, get)?;
            Ok(json!({"balances":summary,"positions":holdings}))
        }
        Command::Orders => {
            let mut url = endpoint(env, "port/v1/orders/me")?;
            url.query_pairs_mut()
                .append_pair("Status", "All")
                .append_pair("FieldGroups", "DisplayAndFormat");
            pages(url, get)
        }
        Command::History(options) => {
            let client = get(&endpoint(env, "port/v1/clients/me")?)?;
            let key = client["ClientKey"]
                .as_str()
                .context("Saxo did not return a ClientKey")?;
            let mut url = endpoint(env, "hist/v4/performance/timeseries")?;
            options.configure(&mut url, key)?;
            options.report(&get(&url)?, client["DefaultCurrency"].as_str())
        }
        Command::Transactions(period) | Command::Performance(period) => {
            let (from, to) = period.dates()?;
            let client = get(&endpoint(env, "port/v1/clients/me")?)?;
            let key = client["ClientKey"]
                .as_str()
                .context("Saxo did not return a ClientKey")?;
            let transactions = matches!(cmd, Command::Transactions(_));
            let mut url = endpoint(
                env,
                if transactions {
                    "hist/v1/transactions"
                } else {
                    "hist/v4/performance/summary"
                },
            )?;
            url.query_pairs_mut()
                .append_pair("ClientKey", key)
                .append_pair("FromDate", &from.to_string())
                .append_pair("ToDate", &to.to_string());
            if transactions {
                pages(url, get)
            } else {
                get(&url)
            }
        }
        _ => bail!("Expected a portfolio query"),
    }
}

#[derive(Deserialize)]
struct Page {
    #[serde(rename = "Data")]
    rows: Vec<Value>,
    #[serde(rename = "__next")]
    next: Option<String>,
    #[serde(rename = "__count")]
    count: Option<usize>,
}

fn pages(mut base: Url, mut get: impl FnMut(&Url) -> Result<Value>) -> Result<Value> {
    const SIZE: usize = 100;
    base.query_pairs_mut()
        .append_pair("$top", &SIZE.to_string());
    let mut url = base.clone();
    let mut visited = HashSet::new();
    let mut rows = Vec::new();
    let mut expected = 0;
    let mut previous_start = 0;
    loop {
        ensure!(
            visited.len() < 1000 && visited.insert(url.clone()),
            "Invalid pagination loop. No partial data returned"
        );
        let page: Page =
            serde_json::from_value(get(&url)?).context("Expected a Saxo Data collection")?;
        let size = page.rows.len();
        expected = expected.max(page.count.unwrap_or(0));
        ensure!(
            size == 0 || rows[previous_start..] != page.rows,
            "Saxo repeated a page. No partial data returned"
        );
        previous_start = rows.len();
        rows.extend(page.rows);
        if let Some(next) = page.next.filter(|n| !n.is_empty()) {
            url = next_page(&url, &next)?;
        } else if size == SIZE || rows.len() < expected {
            // Transactions can omit __next on a full page. Preserve the original filters.
            ensure!(
                size > 0,
                "Saxo ended the collection before its reported count"
            );
            url = base.clone();
            url.query_pairs_mut()
                .append_pair("$skip", &rows.len().to_string());
        } else {
            break;
        }
    }
    Ok(Value::Array(rows))
}

fn next_page(current: &Url, link: &str) -> Result<Url> {
    let next = current.join(link)?;
    let path = current.path().trim_end_matches('/');
    let next_path = next.path().trim_end_matches('/');
    // SIM sometimes omits /sim. Keep the original host and endpoint for every bearer request.
    ensure!(
        next.origin() == current.origin()
            && next.username().is_empty()
            && next.password().is_none()
            && (next_path == path || path.strip_prefix("/sim") == Some(next_path))
            && next.query().is_some(),
        "Refusing an unexpected Saxo pagination link"
    );
    let mut result = current.clone();
    result.set_query(next.query());
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Period;
    #[test]
    fn only_query_can_change() {
        let url = endpoint(Env::Sim, "port/v1/accounts/me").unwrap();
        for link in [
            "https://evil.example/openapi/port/v1/accounts/me?a",
            "//evil.example/?x",
            "/openapi/port/v1/orders/me?x",
            "http://gateway.saxobank.com/openapi/port/v1/accounts/me?x",
        ] {
            assert!(next_page(&url, link).is_err());
        }
        assert!(
            next_page(
                &endpoint(Env::Live, "port/v1/accounts/me").unwrap(),
                "/sim/openapi/port/v1/accounts/me?x"
            )
            .is_err()
        );
    }
    #[test]
    fn combines_pages_without_leaving_sim() {
        let mut n = 0;
        let result = query(Env::Sim, &Command::Portfolio, |url| {
            assert_eq!(url.host_str(), Some("gateway.saxobank.com"));
            assert!(url.path().starts_with("/sim/openapi/port/v1/"));
            n += 1;
            Ok(match n {
                1 => {
                    assert!(url.path().ends_with("/balances/me"));
                    json!({"CashBalance":1})
                }
                2 => {
                    assert!(url.path().ends_with("/positions/me"));
                    json!({"Data":[1],"__next":"/openapi/port/v1/positions/me/?$skip=1"})
                }
                3 => {
                    assert_eq!(url.query(), Some("$skip=1"));
                    json!({"Data":[2]})
                }
                _ => panic!(),
            })
        })
        .unwrap();
        assert_eq!(
            result,
            json!({"balances":{"CashBalance":1},"positions":[1,2]})
        );
    }
    #[test]
    fn refuses_partial_data() {
        for page in [
            json!({"Data":[],"__next":"?same"}),
            json!({"missing":"data"}),
        ] {
            assert!(query(Env::Sim, &Command::Accounts, |_| Ok(page.clone())).is_err());
        }
    }
    #[test]
    fn transactions_without_next_preserve_filters_and_order() {
        for total in [0usize, 99, 100, 123, 200, 320] {
            let mut offsets = vec![];
            let cmd = Command::Transactions(Period {
                from: Some("2026-01-01".parse().unwrap()),
                to: Some("2026-12-23".parse().unwrap()),
            });
            let result = query(Env::Live, &cmd, |url| {
                if url.path().ends_with("/clients/me") {
                    return Ok(json!({"ClientKey":"a+b/="}));
                }
                assert_eq!(url.path(), "/openapi/hist/v1/transactions");
                let q = url
                    .query_pairs()
                    .collect::<std::collections::HashMap<_, _>>();
                assert_eq!(q["ClientKey"], "a+b/=");
                assert_eq!(q["FromDate"], "2026-01-01");
                assert_eq!(q["ToDate"], "2026-12-23");
                assert_eq!(q["$top"], "100");
                let offset = q.get("$skip").map_or(0, |v| v.parse::<usize>().unwrap());
                offsets.push(offset);
                let part = (offset..total.min(offset + 100)).collect::<Vec<_>>();
                Ok(json!({"Data":part}))
            })
            .unwrap();
            assert_eq!(result, json!((0..total).collect::<Vec<_>>()));
            assert_eq!(offsets, (0..=total).step_by(100).collect::<Vec<_>>());
        }
    }

    #[test]
    fn count_can_signal_more_rows_after_a_short_page() {
        let url = endpoint(Env::Sim, "hist/v1/transactions").unwrap();
        let result = pages(url, |url| {
            if url.query_pairs().any(|(k, v)| k == "$skip" && v == "2") {
                Ok(json!({"Data":[3]}))
            } else {
                Ok(json!({"Data":[1,2],"__count":3,"__next":""}))
            }
        })
        .unwrap();
        assert_eq!(result, json!([1, 2, 3]));
    }

    #[test]
    fn missing_or_repeated_pages_fail_without_partial_results() {
        let url = endpoint(Env::Live, "hist/v1/transactions").unwrap();
        let mut calls = 0;
        let repeated = pages(url.clone(), |_| {
            calls += 1;
            Ok(json!({"Data":vec![1;100]}))
        });
        assert!(repeated.is_err());
        assert_eq!(calls, 2);
        assert!(pages(url, |_| Ok(json!({"Data":[],"__count":1}))).is_err());
    }

    #[test]
    fn history_uses_client_key_and_dates() {
        let dates = || Period {
            from: None,
            to: Some("2026-03-01".parse().unwrap()),
        };
        for cmd in [
            Command::Transactions(dates()),
            Command::Performance(dates()),
        ] {
            let result = query(Env::Live, &cmd, |url| {
                assert!(!url.path().contains("/sim/"));
                if url.path().ends_with("/clients/me") {
                    return Ok(json!({"ClientKey":"a+b/="}));
                }
                let q = url
                    .query_pairs()
                    .collect::<std::collections::HashMap<_, _>>();
                assert_eq!(q["ClientKey"], "a+b/=");
                assert_eq!(q["FromDate"], "2026-01-31");
                assert_eq!(q["ToDate"], "2026-03-01");
                Ok(match url.path() {
                    "/openapi/hist/v1/transactions" => json!({"Data":[1]}),
                    "/openapi/hist/v4/performance/summary" => json!({"AccumulatedProfitLoss":100}),
                    _ => panic!(),
                })
            })
            .unwrap();
            assert!(result.is_array() || result.is_object());
        }
    }
}
