#[cfg(feature = "liquid")]
use crate::chain::AssetId;
use crate::chain::{Network, Transaction, TxOut};
use std::collections::HashMap;

use electrs_macros::trace;

const VSIZE_BIN_WIDTH: u64 = 50_000; // in vbytes

pub struct TxFeeInfo {
    // in satoshis; on Elements, in the fee's asset (see `get_tx_fee`)
    pub fee: u64,
    pub vsize: u64,         // in virtual bytes (= weight/4)
    pub fee_per_vbyte: f64, // in sat/vb
}

impl TxFeeInfo {
    pub fn new(tx: &Transaction, prevouts: &HashMap<u32, &TxOut>, network: Network) -> Self {
        let fee = get_tx_fee(tx, prevouts, network);

        let weight = tx.weight();
        #[cfg(not(feature = "liquid"))] // rust-bitcoin has a wrapper Weight type
        let weight = weight.to_wu();

        let vsize_float = weight as f64 / 4f64; // for more accurate sat/vB

        TxFeeInfo {
            fee,
            vsize: vsize_float.ceil() as u64,
            fee_per_vbyte: fee as f64 / vsize_float,
        }
    }
}

/// The fee a transaction pays: what its inputs hold over what its outputs
/// carry. Zero when any input's previous output is not known, as the fee
/// cannot be told.
#[cfg(not(feature = "liquid"))]
pub fn get_tx_fee(tx: &Transaction, prevouts: &HashMap<u32, &TxOut>, _network: Network) -> u64 {
    if tx.is_coinbase() {
        return 0;
    }

    if !(0..tx.input.len() as u32).all(|i| prevouts.contains_key(&i)) {
        return 0;
    }

    let total_in: u64 = (0..tx.input.len() as u32)
        .map(|i| prevouts[&i].value.to_sat())
        .sum();
    let total_out: u64 = tx.output.iter().map(|vout| vout.value.to_sat()).sum();
    total_in.saturating_sub(total_out)
}

/// The fee a transaction pays, as one amount.
///
/// On Elements a fee is an explicit fee output, and on a chain with an open
/// fee market (Sequentia) it may be paid in any asset. The amount is:
///
/// - the total of the fee outputs in the network's native asset, when that
///   is not zero;
/// - otherwise the total in the first asset, in the order of the fee outputs,
///   that a fee is paid in, so that a transaction paying in another asset
///   does not read as paying nothing;
/// - zero for a transaction that pays no fee in any asset.
///
/// The amount alone does not say which asset it is in: `fees_by_asset` does.
#[cfg(feature = "liquid")]
pub fn get_tx_fee(tx: &Transaction, _prevouts: &HashMap<u32, &TxOut>, network: Network) -> u64 {
    let fees = fees_by_asset(tx);
    let native = network.native_asset();
    fees.iter()
        .find(|(asset, value)| asset == native && *value > 0)
        .or_else(|| fees.iter().find(|(_, value)| *value > 0))
        .map_or(0, |(_, value)| *value)
}

/// The fee a transaction pays, by asset, in the order its fee outputs appear.
/// The node relays only transactions paying one fee asset; a block may still
/// hold one paying several, so all are returned.
#[cfg(feature = "liquid")]
pub fn fees_by_asset(tx: &Transaction) -> Vec<(AssetId, u64)> {
    let mut fees: Vec<(AssetId, u64)> = vec![];
    for out in tx.output.iter().filter(|o| o.is_fee()) {
        // is_fee() means an explicit asset and value.
        let (asset, value) = match (out.asset.explicit(), out.value.explicit()) {
            (Some(a), Some(v)) => (a, v),
            _ => continue,
        };
        match fees.iter_mut().find(|(a, _)| *a == asset) {
            Some((_, total)) => *total = total.saturating_add(value),
            None => fees.push((asset, value)),
        }
    }
    fees
}

#[trace]
pub fn make_fee_histogram(mut entries: Vec<&TxFeeInfo>) -> Vec<(f64, u64)> {
    entries.sort_unstable_by(|e1, e2| e1.fee_per_vbyte.partial_cmp(&e2.fee_per_vbyte).unwrap());

    let mut histogram = vec![];
    let mut bin_size = 0;
    let mut last_fee_rate = 0.0;
    for e in entries.iter().rev() {
        if bin_size > VSIZE_BIN_WIDTH && last_fee_rate != e.fee_per_vbyte {
            // vsize of transactions paying >= last_fee_rate
            histogram.push((last_fee_rate, bin_size));
            bin_size = 0;
        }
        last_fee_rate = e.fee_per_vbyte;
        bin_size += e.vsize;
    }
    if bin_size > 0 {
        histogram.push((last_fee_rate, bin_size));
    }
    histogram
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(feature = "liquid"))]
    #[test]
    fn fee_is_inputs_over_outputs() {
        use bitcoin::{absolute::LockTime, transaction::Version, Amount, OutPoint, TxIn};
        use bitcoin::hashes::Hash;

        let txout = |sats| TxOut {
            value: Amount::from_sat(sats),
            script_pubkey: vec![0x51].into(),
        };
        let txin = |n| TxIn {
            previous_output: OutPoint::new(bitcoin::Txid::from_byte_array([n; 32]), 0),
            ..Default::default()
        };
        let tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![txin(1), txin(2)],
            output: vec![txout(60_000), txout(30_000)],
        };
        let (first, second) = (txout(50_000), txout(45_000));

        let mut prevouts: HashMap<u32, &TxOut> = HashMap::new();
        prevouts.insert(0, &first);
        prevouts.insert(1, &second);
        assert_eq!(get_tx_fee(&tx, &prevouts, Network::Regtest), 5_000);
        let info = TxFeeInfo::new(&tx, &prevouts, Network::Regtest);
        assert_eq!(info.fee, 5_000);
        assert!(info.fee_per_vbyte > 0.0);

        // An input whose previous output is not known: no fee can be told,
        // and none is made up — even when the remaining known inputs alone
        // exceed the outputs.
        prevouts.remove(&1);
        assert_eq!(get_tx_fee(&tx, &prevouts, Network::Regtest), 0);

        let large_first = txout(120_000);
        let mut partial_prevouts: HashMap<u32, &TxOut> = HashMap::new();
        partial_prevouts.insert(0, &large_first);
        assert_eq!(get_tx_fee(&tx, &partial_prevouts, Network::Regtest), 0);
    }

    #[cfg(feature = "liquid")]
    #[test]
    fn fee_is_read_from_the_fee_outputs_in_any_asset() {
        use elements::{confidential, LockTime, TxIn};

        let network = Network::LiquidRegtest;
        let native = *network.native_asset();
        let other = AssetId::from_slice(&[3u8; 32]).unwrap();
        let another = AssetId::from_slice(&[4u8; 32]).unwrap();
        assert!(native != other && native != another);

        let payment = |asset: AssetId, value: u64| TxOut {
            asset: confidential::Asset::Explicit(asset),
            value: confidential::Value::Explicit(value),
            script_pubkey: vec![0x51].into(),
            ..Default::default()
        };
        let tx = |output: Vec<TxOut>| Transaction {
            version: 2,
            lock_time: LockTime::ZERO,
            input: vec![TxIn::default()],
            output,
        };
        let fee = |tx: &Transaction| get_tx_fee(tx, &HashMap::new(), network);

        // No fee output: no fee.
        let t = tx(vec![payment(native, 1_000)]);
        assert_eq!(fee(&t), 0);
        assert!(fees_by_asset(&t).is_empty());

        // The native asset, over several fee outputs.
        let t = tx(vec![
            payment(native, 1_000),
            TxOut::new_fee(300, native),
            TxOut::new_fee(200, native),
        ]);
        assert_eq!(fee(&t), 500);
        assert_eq!(fees_by_asset(&t), vec![(native, 500)]);

        // Another asset only: its fee, not zero.
        let t = tx(vec![payment(other, 1_000), TxOut::new_fee(700, other)]);
        assert_eq!(fee(&t), 700);
        assert_eq!(TxFeeInfo::new(&t, &HashMap::new(), network).fee, 700);
        assert!(TxFeeInfo::new(&t, &HashMap::new(), network).fee_per_vbyte > 0.0);
        assert_eq!(fees_by_asset(&t), vec![(other, 700)]);

        // Several assets, none native: the first fee output's asset, summed.
        // (A fee output of nothing does not make an asset the first.)
        let t = tx(vec![
            TxOut::new_fee(0, other),
            TxOut::new_fee(40, another),
            TxOut::new_fee(2, another),
        ]);
        assert_eq!(fee(&t), 42);
        assert_eq!(fees_by_asset(&t), vec![(other, 0), (another, 42)]);
        let t = tx(vec![
            TxOut::new_fee(40, another),
            TxOut::new_fee(700, other),
            TxOut::new_fee(2, another),
        ]);
        assert_eq!(fee(&t), 42);
        assert_eq!(fees_by_asset(&t), vec![(another, 42), (other, 700)]);

        // The native asset comes first wherever its fee output is ...
        let t = tx(vec![TxOut::new_fee(700, other), TxOut::new_fee(300, native)]);
        assert_eq!(fee(&t), 300);
        // ... unless it pays nothing.
        let t = tx(vec![TxOut::new_fee(0, native), TxOut::new_fee(700, other)]);
        assert_eq!(fee(&t), 700);

        // A blinded output with an empty script is not a fee output.
        let mut blinded = TxOut::new_fee(900, other);
        blinded.value = confidential::Value::Null;
        let t = tx(vec![blinded]);
        assert_eq!(fee(&t), 0);
    }
}
