use crate::output::table;
use anyhow::{Context, Result, ensure};
use chrono::{Datelike, NaiveDate, Utc};
use clap::Args;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use url::Url;

type Series = BTreeMap<NaiveDate, f64>;

#[derive(Args, Default)]
pub struct History {
    /// Since inception
    #[arg(long, conflicts_with_all=["from","to","ytd"])]
    all: bool,
    /// Start on January 1 of the ending year (default)
    #[arg(long, conflicts_with = "from")]
    ytd: bool,
    /// Start date (YYYY-MM-DD)
    #[arg(long)]
    from: Option<NaiveDate>,
    /// End date (YYYY-MM-DD, default today UTC)
    #[arg(long)]
    to: Option<NaiveDate>,
    /// Include each published observation of cumulative return
    #[arg(long)]
    daily: bool,
}

impl History {
    pub fn dates(&self) -> Result<Option<(NaiveDate, NaiveDate)>> {
        if self.all {
            return Ok(None);
        }
        let to = self.to.unwrap_or_else(|| Utc::now().date_naive());
        let from = self
            .from
            .unwrap_or(to.with_ordinal(1).context("Invalid year")?);
        ensure!(from <= to, "--from must be on or before --to");
        Ok(Some((from, to)))
    }

    pub fn configure(&self, url: &mut Url, key: &str) -> Result<()> {
        let mut q = url.query_pairs_mut();
        let fields = [
            "TimeWeighted_Accumulated",
            "Benchmark",
            "Balance_AccountValue",
            "Balance_CashTransfer",
            "Balance_SecurityTransfer",
        ];
        q.append_pair("ClientKey", key)
            .append_pair("FieldGroups", &fields.join(","));
        if let Some((from, to)) = self.dates()? {
            q.append_pair("FromDate", &from.to_string())
                .append_pair("ToDate", &to.to_string());
        } else {
            q.append_pair("StandardPeriod", "AllTime");
        }
        Ok(())
    }

    pub fn report(&self, data: &Value, currency: Option<&str>) -> Result<Value> {
        let portfolio = series(&data["TimeWeighted"]["Accumulated"])?;
        let (&start, _) = portfolio
            .first_key_value()
            .context("No portfolio returns available for this period")?;
        let (&end, _) = portfolio.last_key_value().unwrap();
        let benchmark = series(&data["Benchmark"])?;
        let names: BTreeSet<_> = data["Benchmark"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|point| point["Allocations"].as_array().into_iter().flatten())
            .filter_map(|allocation| allocation["Name"].as_str())
            .map(|name| name.chars().filter(|c| !c.is_control()).collect::<String>())
            .collect();
        let name = if names.is_empty() {
            "Saxo benchmark".to_string()
        } else {
            names.into_iter().collect::<Vec<_>>().join(" / ")
        };
        let years: BTreeSet<_> = portfolio.keys().map(Datelike::year).collect();
        let annual: Vec<_> = years
            .into_iter()
            .map(|year| {
                let mut row = compare_periods(
                    period(&portfolio, Some(year)),
                    period(&benchmark, Some(year)),
                );
                row["year"] = json!(year);
                row
            })
            .collect();

        let mut result = json!({
            "from":start, "through":end, "currency":currency,
            "benchmark_name":name, "annual":annual,
            "total":compare_periods(period(&portfolio,None),period(&benchmark,None)),
            "portfolio":metrics(&portfolio), "benchmark":metrics(&benchmark),
        });
        for (field, key) in [
            ("AccountValue", "ending_value"),
            ("CashTransfer", "net_cash_transfers"),
            ("SecurityTransfer", "net_security_transfers"),
        ] {
            let values = series(&data["Balance"][field])?;
            result[key] = json!(values.get(&end));
        }
        if self.daily {
            let dates: BTreeSet<_> = portfolio.keys().chain(benchmark.keys()).collect();
            result["daily"] = Value::Array(
                dates
                    .into_iter()
                    .map(|date| {
                        let mut row =
                            comparison(portfolio.get(date).copied(), benchmark.get(date).copied());
                        row["date"] = json!(date);
                        row
                    })
                    .collect(),
            );
        }
        Ok(result)
    }
}

fn series(v: &Value) -> Result<Series> {
    let mut values = Series::new();
    if v.is_null() {
        return Ok(values);
    }
    for entry in v.as_array().context("Invalid Saxo time series")? {
        let d = entry["Date"]
            .as_str()
            .context("Missing series date")?
            .parse::<NaiveDate>()?;
        if entry["Value"].is_null() {
            continue;
        }
        let value = entry["Value"]
            .as_f64()
            .filter(|x| x.is_finite())
            .context("Invalid Saxo observation")?;
        ensure!(
            values.insert(d, value).is_none(),
            "Duplicate observation for {d}"
        );
    }
    Ok(values)
}

struct PeriodReturn {
    baseline: Option<NaiveDate>,
    end: NaiveDate,
    value: f64,
}

fn period(series: &Series, year: Option<i32>) -> Option<PeriodReturn> {
    let Some(year) = year else {
        let (&end, &value) = series.last_key_value()?;
        return Some(PeriodReturn {
            baseline: None,
            end,
            value,
        });
    };
    let first = NaiveDate::from_ymd_opt(year, 1, 1)?;
    let last = NaiveDate::from_ymd_opt(year, 12, 31)?;
    let (&end, &value) = series.range(first..=last).next_back()?;
    // Rebase cumulative returns at the preceding year's last observation.
    let prev = series.range(..first).next_back();
    let (baseline, value) = match prev {
        Some((&d, &base)) if d.year() == year - 1 && base > -1.0 => {
            (Some(d), (1.0 + value) / (1.0 + base) - 1.0)
        }
        Some(_) => return None,
        None => (None, value),
    };
    Some(PeriodReturn {
        baseline,
        end,
        value,
    })
}

fn compare_periods(p: Option<PeriodReturn>, b: Option<PeriodReturn>) -> Value {
    let mut row = comparison(p.as_ref().map(|r| r.value), b.as_ref().map(|r| r.value));
    if let (Some(p), Some(b)) = (&p, &b)
        && (p.end != b.end || p.baseline != b.baseline)
    {
        row["gap_pp"] = Value::Null;
    }
    row["portfolio_through"] = json!(p.map(|r| r.end));
    row["benchmark_through"] = json!(b.map(|r| r.end));
    row
}

fn comparison(p: Option<f64>, b: Option<f64>) -> Value {
    json!({"portfolio":p,"benchmark":b,"gap_pp":p.zip(b).map(|(p,b)|100.0*(p-b))})
}

fn metrics(series: &Series) -> Value {
    let Some((&start, _)) = series.first_key_value() else {
        return Value::Null;
    };
    let (&end, &last) = series.last_key_value().unwrap();
    let mut peak = 1.0_f64;
    let mut worst = 0.0_f64;
    let mut current = 0.0;
    for r in series.values() {
        peak = peak.max(1.0 + r);
        current = (1.0 + r) / peak - 1.0;
        worst = worst.min(current);
    }
    let days = (end - start).num_days() + 1;
    let annualized =
        (days >= 365 && last >= -1.0).then(|| (1.0 + last).powf(365.25 / days as f64) - 1.0);
    json!({"from":start,"through":end,"max_drawdown":worst,"current_drawdown":current,"annualized":annualized})
}

fn format_value(v: &Value, scale: f64, unit: &str) -> String {
    v.as_f64()
        .map(|n| format!("{:+.2}{}", n * scale, unit))
        .unwrap_or_else(|| "—".into())
}

pub fn print(out: &mut impl Write, data: &Value) -> Result<()> {
    writeln!(
        out,
        "{} – {} · {} · Time-weighted returns",
        data["from"].as_str().unwrap_or(""),
        data["through"].as_str().unwrap_or(""),
        data["currency"].as_str().unwrap_or("base currency")
    )?;
    let name = data["benchmark_name"].as_str().unwrap_or("Benchmark");
    let b = &data["benchmark"];
    if b.is_null() {
        writeln!(out, "Benchmark unavailable for this period.")?;
    } else {
        writeln!(
            out,
            "Benchmark · {name} · {} – {}",
            b["from"].as_str().unwrap_or(""),
            b["through"].as_str().unwrap_or("")
        )?;
    }
    let pct = |v: &Value| format_value(v, 100.0, "%");
    let row = |label: Value, r: &Value| {
        json!({
            "label":label,"p":pct(&r["portfolio"]),"b":pct(&r["benchmark"]),"gap":format_value(&r["gap_pp"],1.0," pp")
        })
    };
    let mut rows: Vec<_> = data["annual"]
        .as_array()
        .context("Missing annual returns")?
        .iter()
        .map(|r| row(r["year"].clone(), r))
        .collect();
    if rows.len() > 1 {
        rows.push(row(json!("Total"), &data["total"]));
    }
    for (field, label) in [
        ("annualized", "Annualized"),
        ("max_drawdown", "Max drawdown"),
        ("current_drawdown", "Current drawdown"),
    ] {
        let p = &data["portfolio"][field];
        if !p.is_null() {
            rows.push(json!({"label":label,"p":pct(p),"b":pct(&b[field]),"gap":""}));
        }
    }
    let cols = [
        ("Period", "/label"),
        ("Portfolio", "/p"),
        ("Benchmark", "/b"),
        ("Gap", "/gap"),
    ];
    writeln!(out)?;
    table(out, &cols, &rows)?;
    if data["annual"].as_array().is_some_and(|years| {
        years
            .iter()
            .any(|r| r["gap_pp"].is_null() && r["benchmark"].is_number())
    }) {
        writeln!(out, "Gap omitted where return dates differ.")?;
    }
    if let Some(v) = data["ending_value"].as_f64() {
        writeln!(out, "\nEnding value  {v:.2}")?;
    }
    for (k, label) in [
        ("net_cash_transfers", "Net cash transfers"),
        ("net_security_transfers", "Net security transfers"),
    ] {
        if let Some(v) = data[k].as_f64() {
            writeln!(out, "{label}  {v:+.2}")?;
        }
    }
    if let Some(daily) = data["daily"].as_array() {
        writeln!(out, "\nCumulative returns")?;
        let rows: Vec<_> = daily.iter().map(|r| row(r["date"].clone(), r)).collect();
        table(out, &cols, &rows)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cli;
    use clap::Parser;

    fn sample() -> Value {
        json!({
            "TimeWeighted":{"Accumulated":[
                {"Date":"2025-12-31","Value":0.20},
                {"Date":"2026-01-05","Value":-0.04},
                {"Date":"2026-01-06","Value":0.08}
            ]},
            "Benchmark":[
                {"Date":"2026-01-06","Value":0.155,"Allocations":[{"Name":"US 500"}]},
                {"Date":"2025-12-31","Value":0.05}
            ],
            "Balance":{"CashTransfer":[{"Date":"2026-01-05","Value":-500},{"Date":"2026-01-06","Value":-500}]}
        })
    }

    fn near(actual: &Value, expected: f64) {
        assert!((actual.as_f64().unwrap() - expected).abs() < 1e-8);
    }

    #[test]
    fn rebases_annual_returns_and_separates_cash_flows() {
        let r = History {
            daily: true,
            ..History::default()
        }
        .report(&sample(), Some("USD"))
        .unwrap();
        near(&r["annual"][1]["portfolio"], -0.1);
        near(&r["annual"][1]["benchmark"], 0.1);
        near(&r["annual"][1]["gap_pp"], -20.0);
        near(&r["portfolio"]["max_drawdown"], -0.2);
        near(&r["portfolio"]["current_drawdown"], -0.1);
        near(&r["total"]["gap_pp"], -7.5);
        assert!(r["portfolio"]["annualized"].is_null());
        assert_eq!(r["net_cash_transfers"], -500.0);
        assert!(r["daily"][1]["benchmark"].is_null());
        assert!(r["daily"][1]["gap_pp"].is_null());
        let mut out = vec![];
        print(&mut out, &r).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("-20.00 pp") && text.contains("US 500"));
    }

    #[test]
    fn missing_or_stale_benchmark_is_not_a_zero_return() {
        let mut v = sample();
        v["Benchmark"] = json!([{"Date":"2026-01-05","Value":0.0}]);
        let r = History::default().report(&v, None).unwrap();
        assert!(r["total"]["gap_pp"].is_null());
        assert_eq!(r["total"]["benchmark"], 0.0);
        v["Benchmark"] = Value::Null;
        let r = History::default().report(&v, None).unwrap();
        assert!(r["benchmark"].is_null() && r["total"]["gap_pp"].is_null());
        assert!(r.get("daily").is_none());
        assert!(History::default().report(&json!({}), None).is_err());
    }

    #[test]
    fn first_day_loss_and_recovery() {
        let s =
            series(&json!([{"Date":"2025-01-01","Value":-0.4},{"Date":"2026-01-01","Value":0.1}]))
                .unwrap();
        let r = metrics(&s);
        near(&r["max_drawdown"], -0.4);
        near(&r["current_drawdown"], 0.0);
        assert!(r["annualized"].is_number());
        assert!(
            series(&json!([{"Date":"2025-01-01","Value":0},{"Date":"2025-01-01","Value":2}]))
                .is_err()
        );
    }

    #[test]
    fn date_modes_and_query_parameters() {
        for flag in ["--from", "--to"] {
            assert!(Cli::try_parse_from(["saxo", "history", "--all", flag, "2025-01-01"]).is_err());
        }
        let args =
            Cli::try_parse_from(["saxo", "--live", "benchmark", "--to", "2025-04-04"]).unwrap();
        let crate::Command::History(h) = args.command else {
            panic!()
        };
        assert_eq!(h.dates().unwrap().unwrap().0.to_string(), "2025-01-01");
        let mut url = Url::parse("https://example.org").unwrap();
        History {
            all: true,
            ..History::default()
        }
        .configure(&mut url, "a+b")
        .unwrap();
        let q = url.query_pairs().collect::<BTreeMap<_, _>>();
        assert_eq!(q["ClientKey"], "a+b");
        assert_eq!(q["StandardPeriod"], "AllTime");
        assert!(!q.contains_key("FromDate") && q["FieldGroups"].contains("Benchmark"));
    }
}
