//! Where prices come from. Each source turns its own answer into bars as traded, and names only days it really has.

pub mod fred;
pub mod polygon;
pub mod yahoo;

/// Vendors send many prices as 32-bit numbers, so 1255.69 arrives as 1255.68994140625. This gives back what they meant.
fn price(sent: f64) -> f64 {
    let short = sent as f32;
    let meant = if f64::from(short) == sent {
        short.to_string().parse().unwrap_or(sent)
    } else {
        sent
    };
    (meant * 1e4).round() / 1e4
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_price_above_1024_is_off_by_a_hundredth_of_a_cent() {
        assert_eq!(super::price(1255.68994140625), 1255.69);
        assert_eq!(super::price(6267.89), 6267.89);
    }
}
