use crate::{Command, Env};
use anyhow::{Context, Result};
use serde_json::Value;
use std::io::{self, Write};

type Column = (&'static str, &'static str);
const BALANCES: &[Column] = &[
    ("CCY", "/Currency"),
    ("Total value", "/TotalValue"),
    ("Cash", "/CashBalance"),
    ("Available", "/CashAvailableForTrading"),
    ("Non-margin value", "/NonMarginPositionsValue"),
];
const POSITIONS: &[Column] = &[
    ("Account", "/PositionBase/AccountId"),
    ("Symbol", "/DisplayAndFormat/Symbol|/PositionBase/Uic"),
    ("Type", "/PositionBase/AssetType"),
    ("Quantity", "/PositionBase/Amount"),
    ("CCY", "/DisplayAndFormat/Currency"),
    ("Open", "/PositionBase/OpenPrice"),
    ("Current", "/PositionView/CurrentPrice"),
    ("Trade P/L", "/PositionView/ProfitLossOnTrade"),
    ("Delay (min)", "/PositionView/CurrentPriceDelayMinutes"),
];
const ACCOUNTS: &[Column] = &[
    ("Account", "/AccountId"),
    ("Name", "/DisplayName|/AccountType"),
    ("CCY", "/Currency"),
    ("Active", "/Active"),
];
const ORDERS: &[Column] = &[
    ("Order", "/OrderId"),
    ("Account", "/AccountId"),
    ("Symbol", "/DisplayAndFormat/Symbol|/Uic"),
    ("Side", "/BuySell"),
    ("Quantity", "/Amount"),
    ("Type", "/OpenOrderType"),
    ("Price", "/Price"),
    ("Status", "/Status"),
];
const TRANSACTIONS: &[Column] = &[
    ("Date", "/Date"),
    ("Account", "/AccountId"),
    ("Type", "/TransactionTypeDisplay|/TransactionType"),
    ("Event", "/EventDisplay|/Event"),
    ("Symbol", "/Instrument/Symbol"),
    ("CCY", "/Currency"),
    ("Booked", "/BookedAmount"),
];
const PERFORMANCE: &[Column] = &[
    ("From", "/From"),
    ("Through", "/Thru"),
    ("Accumulated P/L", "/AccumulatedProfitLoss"),
    ("Cash", "/TotalCashBalance"),
    ("Open positions", "/TotalOpenPositionsValue"),
    ("Win fraction", "/WinFraction"),
];

fn display(v: &Value) -> String {
    match v {
        Value::String(s) => s.chars().filter(|c| !c.is_control()).collect(),
        Value::Null => "—".into(),
        _ => v.to_string(),
    }
}

pub(crate) fn table(out: &mut impl Write, cols: &[Column], rows: &[Value]) -> Result<()> {
    if rows.is_empty() {
        writeln!(out, "No results.")?;
        return Ok(());
    }
    let mut widths: Vec<_> = cols.iter().map(|(name, _)| name.len()).collect();
    let mut lines: Vec<Vec<String>> = vec![cols.iter().map(|(n, _)| n.to_string()).collect()];
    for row in rows {
        let mut line = Vec::new();
        for (i, (label, paths)) in cols.iter().enumerate() {
            let v = paths
                .split('|')
                .filter_map(|path| row.pointer(path))
                .find(|v| !v.is_null())
                .unwrap_or(&Value::Null);
            let mut s = display(v);
            if matches!(*label, "Date" | "From" | "Through") && s.as_bytes().get(10) == Some(&b'T')
            {
                s.truncate(10);
            }
            widths[i] = widths[i].max(console::measure_text_width(&s));
            line.push(s);
        }
        lines.push(line);
    }
    for line in lines {
        for (i, s) in line.iter().enumerate() {
            write!(out, "{s}")?;
            if i + 1 < line.len() {
                write!(
                    out,
                    "{:width$}",
                    "",
                    width = widths[i] + 2 - console::measure_text_width(s)
                )?;
            }
        }
        writeln!(out)?;
    }
    Ok(())
}

fn list(v: &Value) -> Result<&[Value]> {
    Ok(v.as_array().context("Expected an array")?)
}

pub fn print(cmd: &Command, env: Env, data: &Value, json: bool) -> Result<()> {
    let mut out = io::stdout().lock();
    if json {
        serde_json::to_writer_pretty(&mut out, data)?;
        writeln!(out)?;
        return Ok(());
    }
    if !matches!(cmd, Command::Status) {
        writeln!(out, "Saxo · {}", env.name())?;
    }
    match cmd {
        Command::Status => {
            for (key, value) in data.as_object().context("Expected status")? {
                writeln!(out, "{key:<18}{}", display(value))?;
            }
            Ok(())
        }
        Command::Portfolio => {
            table(&mut out, BALANCES, std::slice::from_ref(&data["balances"]))?;
            writeln!(out, "\nPositions")?;
            table(&mut out, POSITIONS, list(&data["positions"])?)
        }
        Command::Accounts => table(&mut out, ACCOUNTS, list(data)?),
        Command::Balances => table(&mut out, BALANCES, std::slice::from_ref(data)),
        Command::Positions => table(&mut out, POSITIONS, list(data)?),
        Command::Orders => table(&mut out, ORDERS, list(data)?),
        Command::Transactions(_) => table(&mut out, TRANSACTIONS, list(data)?),
        Command::History(_) => crate::history::print(&mut out, data),
        Command::Performance(_) => table(&mut out, PERFORMANCE, std::slice::from_ref(data)),
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn missing_price_is_distinct_from_zero() {
        let mut buf = Vec::new();
        table(&mut buf,POSITIONS,&[json!({"DisplayAndFormat":{"Symbol":"ABC\n"},"PositionView":{"ProfitLossOnTrade":0}})]).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("ABC") && text.contains('—') && text.contains('0'));
    }
}
