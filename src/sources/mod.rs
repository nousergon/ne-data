//! Where the data comes from. Each source turns its own answer into what we keep, and names only days it really has.

pub mod feed;
pub mod fred;
pub mod fund;
pub mod polygon;
pub mod sec;
pub mod thirteen_f;
pub mod wikipedia;
pub mod xbrl;
pub mod yahoo;

/// Vendors send many prices as 32-bit numbers, so 1255.69 arrives as 1255.68994140625. This gives back what they meant.
fn meant(sent: f64) -> f64 {
    let short = sent as f32;
    if f64::from(short) == sent {
        short.to_string().parse().unwrap_or(sent)
    } else {
        sent
    }
}

fn price(sent: f64) -> f64 {
    (meant(sent) * 1e4).round() / 1e4
}

/// Others write a share class as BRK.B. We and Yahoo write BRK-B.
fn ours(symbol: String) -> String {
    match symbol.split_once('.') {
        Some((name, class)) if class.len() == 1 => format!("{name}-{class}"),
        _ => symbol,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_price_above_1024_is_off_by_a_hundredth_of_a_cent() {
        assert_eq!(super::price(1255.68994140625), 1255.69);
        assert_eq!(super::price(6267.89), 6267.89);
    }
}
