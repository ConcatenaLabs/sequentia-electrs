use crate::chain::{
    address, BlockHash, Network, OutPoint, Script, Sequence, Transaction, TxIn, TxMerkleNode,
    TxOut, Txid,
};
use crate::config::Config;
use crate::errors;
use crate::new_index::{compute_script_hash, Query, SpendingInput, Utxo};
#[cfg(feature = "liquid")]
use crate::util::optional_value_for_newer_blocks;
#[cfg_attr(feature = "sequentia", allow(unused_imports))]
use crate::util::{
    create_socket, electrum_merkle, extract_tx_prevouts, get_innerscripts, get_tx_fee, has_prevout,
    is_coinbase, BlockHeaderMeta, BlockId, FullHash, ScriptToAddr, ScriptToAsm, TransactionStatus,
    DEFAULT_BLOCKHASH,
};
#[cfg(not(feature = "liquid"))]
use bitcoin::consensus::encode;

use bitcoin::hashes::FromSliceError as HashError;
use bitcoin::hex::{self, DisplayHex, FromHex, HexToBytesIter};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::server::conn::http1::Builder as ServerBuilder;
use hyper::{body::Bytes, service::service_fn, Method, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};

use std::pin::pin;
use std::str::FromStr;
use std::{fs, time};

use electrs_macros::trace;
#[cfg(feature = "sequentia")]
use crate::elements::contracts;

#[cfg(feature = "liquid")]
use {
    crate::elements::{ebcompact::*, peg::PegoutValue, AssetSorting, IssuanceValue},
    elements::{encode, secp256k1_zkp as zkp, AssetId},
};

use serde::Serialize;
use std::collections::HashMap;
use std::num::ParseIntError;
use std::os::unix::fs::FileTypeExt;
use std::sync::Arc;
use std::thread;
use url::form_urlencoded;

const CHAIN_TXS_PER_PAGE: usize = 25;
const MAX_MEMPOOL_TXS: usize = 50;
const BLOCK_LIMIT: usize = 10;
const ADDRESS_SEARCH_LIMIT: usize = 10;

const REQUEST_HEADER_TIMEOUT: time::Duration = time::Duration::from_secs(10);
const REQUEST_BODY_TIMEOUT: time::Duration = time::Duration::from_secs(30);
const MAX_BODY_SIZE: usize = 1_000_000;

/// The most requests answered at once. Answering one reads the index, and may
/// ask the node, without yielding, so each is answered on a thread of its own
/// (the runtime's blocking pool) and the threads that accept connections and
/// read requests are never held up by one.
const MAX_CONCURRENT_REQUESTS: usize = 64;
/// The most contract requests (`/contracts/...`, `/tx/:txid/contracts`)
/// answered at once. One may decode many transactions, so they are kept to a
/// few of the places above and cannot crowd out the rest.
const MAX_CONCURRENT_CONTRACT_REQUESTS: usize = 4;
/// How long a request waits for its turn before it is answered 503.
const REQUEST_QUEUE_TIMEOUT: time::Duration = time::Duration::from_secs(30);

#[cfg(feature = "liquid")]
const ASSETS_PER_PAGE: usize = 25;
#[cfg(feature = "liquid")]
const ASSETS_MAX_PER_PAGE: usize = 100;
#[cfg(feature = "liquid")]
const START_OF_LIQUID_DISCOUNT_CT_POLICY: u32 = 1734120000; // Friday, December 13, 2024, 20:00 GMT

const TTL_LONG: u32 = 157_784_630; // ttl for static resources (5 years)
const TTL_SHORT: u32 = 10; // ttl for volatie resources
const TTL_MEMPOOL_RECENT: u32 = 5; // ttl for GET /mempool/recent
#[cfg(not(feature = "sequentia"))]
const CONF_FINAL: usize = 10; // reorgs deeper than this are considered unlikely

#[derive(Serialize, Deserialize)]
struct BlockValue {
    id: BlockHash,
    height: u32,
    version: u32,
    timestamp: u32,
    tx_count: u32,
    size: u32,
    weight: u64,
    merkle_root: TxMerkleNode,
    previousblockhash: Option<BlockHash>,
    mediantime: u32,

    #[cfg(not(feature = "liquid"))]
    nonce: u32,
    #[cfg(not(feature = "liquid"))]
    bits: bitcoin::pow::CompactTarget,
    #[cfg(not(feature = "liquid"))]
    difficulty: f64,

    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    ext: Option<elements::BlockExtData>,

    // SEQUENTIA: the Bitcoin (testnet4) block this Sequentia block is anchored
    // to. Parsed from the header by the rust-elements `sequentia` feature.
    #[cfg(feature = "sequentia")]
    #[serde(skip_serializing_if = "Option::is_none")]
    bitcoin_anchor: Option<BitcoinAnchorValue>,

    // SEQUENTIA: the decoded PoS BLS committee certificate (None if the block's
    // solution isn't a BLS cert, e.g. genesis or an escaping-stall block).
    #[cfg(feature = "sequentia")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pos_certificate: Option<PosCertificate>,

    // SEQUENTIA: whether this block is checkpoint-finalized (height <=
    // getcheckpointinfo.finalized_height). Deliberately never set: /block is
    // served purely from the index with no per-request daemon RPC (see the
    // handler note), so finality lives at /sequentia/checkpoints instead.
    #[cfg(feature = "sequentia")]
    #[serde(skip_serializing_if = "Option::is_none")]
    finalized: Option<bool>,
}

// SEQUENTIA: a block's Bitcoin anchor (height + hash on Bitcoin testnet4).
#[cfg(feature = "sequentia")]
#[derive(Serialize, Deserialize)]
struct BitcoinAnchorValue {
    height: u32,
    hash: BlockHash,
}

// SEQUENTIA: one signing member of the PoS BLS committee, as carried in the
// block's proof solution (258 bytes: secp_pubkey(33) ‖ vrf_proof(81) ‖
// bls_pubkey(48) ‖ bls_pop(96); sizes from src/{pubkey,vrf,bls}.h).
#[cfg(feature = "sequentia")]
#[derive(Serialize, Deserialize)]
struct PosCommitteeMember {
    secp_pubkey: String,
    vrf_proof: String,
    bls_pubkey: String,
    bls_pop: String,
}

// SEQUENTIA: the BLS committee certificate decoded from a block's proof solution.
// Two encodings (node src/pos.h; doc/sequentia/04-proof-of-stake.md §4):
//   bitfield (public fixed-size committee — the current chain,
//   BuildPosBlsBitfieldSolution):
//     <leader_sig> <agg_sig(96)> <bitfield(≤⌈K/8⌉, trailing zero bytes trimmed)>
//   full-member (legacy sortitioned committees, BuildPosBlsSolution):
//     <leader_sig> <agg_sig(96)> <member_1(258)> ... <member_m(258)>
#[cfg(feature = "sequentia")]
#[derive(Serialize, Deserialize)]
struct PosCertificate {
    leader_sig: String,
    agg_sig: String,
    // how many committee members signed: the bitfield popcount, or the number
    // of embedded members in the full-member form.
    signer_count: usize,
    // bitfield form only: hex signer bitfield, bit i (LSB-first within each
    // byte) set == registered public-committee member i signed.
    #[serde(skip_serializing_if = "Option::is_none")]
    signer_bitfield: Option<String>,
    // full-member form only: the embedded signing members.
    #[serde(skip_serializing_if = "Option::is_none")]
    members: Option<Vec<PosCommitteeMember>>,
}

// The signer bitfield covers at most MAX_POS_PUBLIC_COMMITTEE_SIZE = 1000
// seats (node src/pos.h), i.e. 125 bytes — well below a 258-byte member push,
// so the two certificate forms cannot be confused.
#[cfg(feature = "sequentia")]
const POS_MAX_BITFIELD_BYTES: usize = (1000 + 7) / 8;

#[cfg(feature = "sequentia")]
fn parse_pos_bls_certificate(solution: &Script) -> Option<PosCertificate> {
    use elements::script::Instruction::PushBytes;
    // The solution is a sequence of canonical data pushes; collect their payloads.
    let mut pushes: Vec<&[u8]> = Vec::new();
    for ins in solution.instructions() {
        match ins {
            Ok(PushBytes(b)) => pushes.push(b),
            // A non-push opcode (or malformed) means this isn't a BLS certificate
            // (e.g. an escaping-stall leader-only solution); don't force a shape.
            _ => return None,
        }
    }
    // Both forms open with <leader_sig> <agg_sig(96)> and carry ≥1 more push.
    if pushes.len() < 3 || pushes[0].is_empty() || pushes[1].len() != 96 {
        return None;
    }
    let leader_sig = pushes[0].to_lower_hex_string();
    let agg_sig = pushes[1].to_lower_hex_string();
    // Bitfield form: exactly three pushes, the third being the signer bitfield.
    if pushes.len() == 3 && !pushes[2].is_empty() && pushes[2].len() <= POS_MAX_BITFIELD_BYTES {
        return Some(PosCertificate {
            leader_sig,
            agg_sig,
            signer_count: pushes[2].iter().map(|b| b.count_ones() as usize).sum(),
            signer_bitfield: Some(pushes[2].to_lower_hex_string()),
            members: None,
        });
    }
    // Full-member form: every remaining push is one 258-byte member.
    let members = pushes[2..]
        .iter()
        .map(|m| {
            if m.len() != 258 {
                return None;
            }
            Some(PosCommitteeMember {
                secp_pubkey: m[0..33].to_lower_hex_string(), // 33
                vrf_proof: m[33..114].to_lower_hex_string(), // 81
                bls_pubkey: m[114..162].to_lower_hex_string(), // 48
                bls_pop: m[162..258].to_lower_hex_string(), // 96
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(PosCertificate {
        leader_sig,
        agg_sig,
        signer_count: members.len(),
        signer_bitfield: None,
        members: Some(members),
    })
}

#[cfg(all(test, feature = "sequentia"))]
mod sequentia_cert_tests {
    use super::*;
    use elements::script::Builder;

    // Build a synthetic full-member BLS-cert solution with `n` committee members,
    // then assert parse_pos_bls_certificate splits every field at the right
    // offset. The current public testnet uses the bitfield form instead (see
    // parses_live_testnet_bitfield_block); this keeps the legacy form covered.
    fn synth_member(seed: u8) -> Vec<u8> {
        let mut m = Vec::with_capacity(258);
        m.extend(std::iter::repeat(seed).take(33)); // secp_pubkey
        m.extend(std::iter::repeat(seed ^ 0x01).take(81)); // vrf_proof
        m.extend(std::iter::repeat(seed ^ 0x02).take(48)); // bls_pubkey
        m.extend(std::iter::repeat(seed ^ 0x03).take(96)); // bls_pop
        m
    }

    #[test]
    fn parses_n_member_certificate() {
        for n in [1usize, 3, 51, 100] {
            let leader_sig = vec![0xABu8; 70];
            let agg_sig = vec![0xCDu8; 96];
            let members: Vec<Vec<u8>> = (0..n).map(|i| synth_member(i as u8)).collect();

            let mut b = Builder::new().push_slice(&leader_sig).push_slice(&agg_sig);
            for m in &members {
                b = b.push_slice(m);
            }
            let solution = b.into_script();

            let cert = parse_pos_bls_certificate(&solution)
                .unwrap_or_else(|| panic!("n={}: expected a cert", n));
            assert_eq!(cert.signer_count, n, "n={n} signer_count");
            assert_eq!(cert.leader_sig, leader_sig.to_lower_hex_string());
            assert_eq!(cert.agg_sig, agg_sig.to_lower_hex_string());
            assert!(cert.signer_bitfield.is_none(), "n={n} full-member cert has no bitfield");
            let cert_members = cert.members.as_ref().expect("full-member cert has members");
            for (i, m) in cert_members.iter().enumerate() {
                let raw = &members[i];
                assert_eq!(m.secp_pubkey, raw[0..33].to_lower_hex_string(), "n={n} m={i} secp");
                assert_eq!(m.vrf_proof, raw[33..114].to_lower_hex_string(), "n={n} m={i} vrf");
                assert_eq!(m.bls_pubkey, raw[114..162].to_lower_hex_string(), "n={n} m={i} blspk");
                assert_eq!(m.bls_pop, raw[162..258].to_lower_hex_string(), "n={n} m={i} blspop");
            }
        }
    }

    #[test]
    fn parses_bitfield_certificate() {
        // <leader_sig> <agg_sig(96)> <bitfield>: bit i (LSB-first) = signer i.
        let leader_sig = vec![0xABu8; 70];
        let agg_sig = vec![0xCDu8; 96];
        let bitfield = vec![0b0001_0011u8, 0x00, 0x80]; // signers 0, 1, 4, 23
        let solution = Builder::new()
            .push_slice(&leader_sig)
            .push_slice(&agg_sig)
            .push_slice(&bitfield)
            .into_script();

        let cert = parse_pos_bls_certificate(&solution).expect("expected a bitfield cert");
        assert_eq!(cert.leader_sig, leader_sig.to_lower_hex_string());
        assert_eq!(cert.agg_sig, agg_sig.to_lower_hex_string());
        assert_eq!(cert.signer_count, 4);
        assert_eq!(cert.signer_bitfield.as_deref(), Some("130080"));
        assert!(cert.members.is_none(), "bitfield cert embeds no members");

        // A 258-byte third push is a member, not an (oversized) bitfield.
        let one_member = Builder::new()
            .push_slice(&leader_sig)
            .push_slice(&agg_sig)
            .push_slice(&synth_member(0x11))
            .into_script();
        let cert = parse_pos_bls_certificate(&one_member).expect("expected a 1-member cert");
        assert!(cert.signer_bitfield.is_none());
        assert_eq!(cert.members.map(|m| m.len()), Some(1));
    }

    // A real block captured from the live public testnet REST API
    // (GET /api/block/<hash>/raw, height 7454, 2026-07-08): the re-genesis
    // chain's public BLS committee certifies blocks in the bitfield form.
    #[test]
    fn parses_live_testnet_bitfield_block() {
        let raw = include_bytes!("../tests/fixtures/sequentia-testnet-block-7454.bin");
        let block: elements::Block = elements::encode::deserialize(raw).expect("decode block");
        assert_eq!(
            block.block_hash().to_string(),
            "75443b2b17b00ad6189cd9d88e5b20d14e8cb00b7bdb69a0ce89c2cf68fb1221"
        );
        let solution = match &block.header.ext {
            elements::BlockExtData::Proof { solution, .. } => solution,
            _ => panic!("expected a Proof header"),
        };
        let cert = parse_pos_bls_certificate(solution).expect("expected a bitfield cert");
        assert_eq!(cert.leader_sig.len(), 70 * 2, "70-byte DER leader signature");
        assert_eq!(cert.agg_sig.len(), 96 * 2, "96-byte BLS aggregate");
        // Seats 0, 1, 3, 4, 5 and 7 signed; the producer trims trailing zero
        // bytes, so the bitfield is 1 byte even on the 20-seat committee.
        assert_eq!(cert.signer_bitfield.as_deref(), Some("bb"));
        assert_eq!(cert.signer_count, 6);
        assert!(cert.members.is_none());
    }

    #[test]
    fn rejects_non_bls_solutions() {
        // leader-only (escaping-stall) solution: single push, no 96-byte aggregate.
        let leader_only = Builder::new().push_slice(&[0xAAu8; 70]).into_script();
        assert!(parse_pos_bls_certificate(&leader_only).is_none());
        // wrong aggregate length (e.g. a 64-byte MuSig2 aggregate).
        let musig = Builder::new()
            .push_slice(&[0xAAu8; 70])
            .push_slice(&[0xBBu8; 64])
            .into_script();
        assert!(parse_pos_bls_certificate(&musig).is_none());
    }
}

impl BlockValue {
    #[cfg_attr(feature = "liquid", allow(unused_variables))]
    fn new(blockhm: BlockHeaderMeta) -> Self {
        let header = blockhm.header_entry.header();
        BlockValue {
            id: header.block_hash(),
            height: blockhm.header_entry.height() as u32,
            #[cfg(not(feature = "liquid"))]
            version: header.version.to_consensus() as u32,
            #[cfg(feature = "liquid")]
            version: header.version,
            timestamp: header.time,
            tx_count: blockhm.meta.tx_count,
            size: blockhm.meta.size,
            weight: blockhm.meta.weight as u64,
            merkle_root: header.merkle_root,
            previousblockhash: if header.prev_blockhash != *DEFAULT_BLOCKHASH {
                Some(header.prev_blockhash)
            } else {
                None
            },
            mediantime: blockhm.mtp,

            #[cfg(not(feature = "liquid"))]
            bits: header.bits,
            #[cfg(not(feature = "liquid"))]
            nonce: header.nonce,
            #[cfg(not(feature = "liquid"))]
            difficulty: header.difficulty_float(),

            #[cfg(feature = "liquid")]
            ext: Some(header.ext.clone()),

            #[cfg(feature = "sequentia")]
            bitcoin_anchor: header
                .bitcoin_anchor
                .map(|(height, hash)| BitcoinAnchorValue { height, hash }),

            #[cfg(feature = "sequentia")]
            pos_certificate: match &header.ext {
                elements::BlockExtData::Proof { solution, .. } => {
                    parse_pos_bls_certificate(solution)
                }
                _ => None,
            },

            // Filled in by the /block handler (needs an RPC call for finality).
            #[cfg(feature = "sequentia")]
            finalized: None,
        }
    }
}

#[derive(Serialize)]
struct TransactionValue {
    txid: Txid,
    version: u32,
    locktime: u32,
    vin: Vec<TxInValue>,
    vout: Vec<TxOutValue>,
    size: u32,
    weight: u64,
    fee: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<TransactionStatus>,

    // SEQUENTIA: fees are paid in any accepted asset, so `fee` is the amount
    // in `fee_asset`, the asset of the transaction's fee output. A block may
    // hold a transaction paying fees in several assets (the node relays only
    // one); `fees` then lists each, and `fee`/`fee_asset` are the first.
    #[cfg(feature = "sequentia")]
    #[serde(skip_serializing_if = "Option::is_none")]
    fee_asset: Option<AssetId>,
    #[cfg(feature = "sequentia")]
    #[serde(skip_serializing_if = "Option::is_none")]
    fees: Option<Vec<FeeValue>>,

    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    discount_vsize: Option<usize>,

    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    discount_weight: Option<usize>,
}

impl TransactionValue {
    fn new(
        tx: Transaction,
        blockid: Option<BlockId>,
        txos: &HashMap<OutPoint, TxOut>,
        config: &Config,
        #[cfg(feature = "liquid")] next_height: u32,
    ) -> Self {
        let prevouts = extract_tx_prevouts(&tx, &txos, true);
        #[cfg(feature = "liquid")]
        let supervision_in_force = {
            let height = blockid.as_ref().map_or(next_height, |b| b.height as u32);
            crate::elements::asset::supervision_active(config.supervised_assets_height, height)
        };
        let vins: Vec<TxInValue> = tx
            .input
            .iter()
            .enumerate()
            .map(|(index, txin)| {
                TxInValue::new(
                    txin,
                    prevouts.get(&(index as u32)).cloned(),
                    config,
                    #[cfg(feature = "liquid")]
                    &tx.output,
                    #[cfg(feature = "liquid")]
                    supervision_in_force,
                )
            })
            .collect();
        let vouts: Vec<TxOutValue> = tx
            .output
            .iter()
            .map(|txout| TxOutValue::new(txout, config))
            .collect();

        #[cfg(not(feature = "sequentia"))]
        let fee = get_tx_fee(&tx, &prevouts, config.network_type);
        #[cfg(feature = "sequentia")]
        let fees_by_asset = crate::util::fees::fees_by_asset(&tx);
        #[cfg(feature = "sequentia")]
        let fee = fees_by_asset.first().map_or(0, |(_, v)| *v);

        let weight = tx.weight();
        #[cfg(not(feature = "liquid"))] // rust-bitcoin has a wrapper Weight type
        let weight = weight.to_wu();

        TransactionValue {
            txid: tx.compute_txid(),
            #[cfg(not(feature = "liquid"))]
            version: tx.version.0 as u32,
            #[cfg(feature = "liquid")]
            version: tx.version as u32,
            locktime: tx.lock_time.to_consensus_u32(),
            vin: vins,
            vout: vouts,
            size: tx.total_size() as u32,
            weight: weight as u64,
            fee,
            status: Some(TransactionStatus::from(blockid)),

            #[cfg(feature = "sequentia")]
            fee_asset: fees_by_asset.first().map(|(a, _)| *a),
            #[cfg(feature = "sequentia")]
            fees: if fees_by_asset.len() > 1 {
                Some(fees_by_asset.iter().map(|(asset, value)| FeeValue { asset: *asset, value: *value }).collect())
            } else {
                None
            },

            #[cfg(feature = "liquid")]
            discount_vsize: optional_value_for_newer_blocks(
                blockid,
                START_OF_LIQUID_DISCOUNT_CT_POLICY,
                tx.discount_vsize(),
            ),

            #[cfg(feature = "liquid")]
            discount_weight: optional_value_for_newer_blocks(
                blockid,
                START_OF_LIQUID_DISCOUNT_CT_POLICY,
                tx.discount_weight(),
            ),
        }
    }
}

#[cfg(feature = "sequentia")]
#[derive(Serialize)]
struct FeeValue {
    asset: AssetId,
    value: u64,
}

#[derive(Serialize, Clone)]
struct TxInValue {
    txid: Txid,
    vout: u32,
    prevout: Option<TxOutValue>,
    scriptsig: Script,
    scriptsig_asm: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    witness: Option<Vec<String>>,
    is_coinbase: bool,
    sequence: Sequence,

    #[serde(skip_serializing_if = "Option::is_none")]
    inner_redeemscript_asm: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inner_witnessscript_asm: Option<String>,

    #[cfg(feature = "liquid")]
    is_pegin: bool,
    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    issuance: Option<IssuanceValue>,
}

impl TxInValue {
    fn new(
        txin: &TxIn,
        prevout: Option<&TxOut>,
        config: &Config,
        #[cfg(feature = "liquid")] outputs: &[TxOut],
        #[cfg(feature = "liquid")] supervision_in_force: bool,
    ) -> Self {
        let witness = &txin.witness;
        #[cfg(feature = "liquid")]
        let witness = &witness.script_witness;

        let witness = if !witness.is_empty() {
            Some(
                witness
                    .iter()
                    .map(DisplayHex::to_lower_hex_string)
                    .collect(),
            )
        } else {
            None
        };

        let is_coinbase = is_coinbase(&txin);

        let innerscripts = prevout.map(|prevout| get_innerscripts(&txin, &prevout));

        TxInValue {
            txid: txin.previous_output.txid,
            vout: txin.previous_output.vout,
            prevout: prevout.map(|prevout| TxOutValue::new(prevout, config)),
            scriptsig_asm: txin.script_sig.to_asm(),
            witness,

            inner_redeemscript_asm: innerscripts
                .as_ref()
                .and_then(|i| i.redeem_script.as_ref())
                .map(ScriptToAsm::to_asm),
            inner_witnessscript_asm: innerscripts
                .as_ref()
                .and_then(|i| i.witness_script.as_ref())
                .map(ScriptToAsm::to_asm),

            is_coinbase,
            sequence: txin.sequence,
            #[cfg(feature = "liquid")]
            is_pegin: txin.is_pegin,
            #[cfg(feature = "liquid")]
            issuance: if txin.has_issuance() {
                Some(IssuanceValue::from_txin(txin, outputs, supervision_in_force))
            } else {
                None
            },

            scriptsig: txin.script_sig.clone(),
        }
    }
}

#[derive(Serialize, Clone)]
struct TxOutValue {
    scriptpubkey: Script,
    scriptpubkey_asm: String,
    scriptpubkey_type: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    scriptpubkey_address: Option<String>,

    #[cfg(not(feature = "liquid"))]
    value: u64,

    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<u64>,

    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    valuecommitment: Option<zkp::PedersenCommitment>,

    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    asset: Option<AssetId>,

    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    assetcommitment: Option<zkp::Generator>,

    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pegout: Option<PegoutValue>,
}

impl TxOutValue {
    fn new(txout: &TxOut, config: &Config) -> Self {
        #[cfg(not(feature = "liquid"))]
        let value = txout.value.to_sat();
        #[cfg(feature = "liquid")]
        let value = txout.value.explicit();

        #[cfg(not(feature = "liquid"))]
        let is_fee = false;
        #[cfg(feature = "liquid")]
        let is_fee = txout.is_fee();

        let script = &txout.script_pubkey;
        let script_asm = script.to_asm();
        let script_addr = script.to_address_str(config.network_type);

        // TODO should the following something to put inside rust-elements lib?
        let script_type = if is_fee {
            "fee"
        } else if script.is_empty() {
            "empty"
        } else if script.is_op_return() {
            "op_return"
        } else if script.is_p2pk() {
            "p2pk"
        } else if script.is_p2pkh() {
            "p2pkh"
        } else if script.is_p2sh() {
            "p2sh"
        } else if script.is_p2wpkh() {
            "v0_p2wpkh"
        } else if script.is_p2wsh() {
            "v0_p2wsh"
        } else if script.is_p2tr() {
            "v1_p2tr"
        } else if script.is_op_return() {
            "provably_unspendable"
        } else {
            "unknown"
        };

        #[cfg(feature = "liquid")]
        let pegout = PegoutValue::from_txout(txout, config.network_type, config.parent_network);

        TxOutValue {
            scriptpubkey: script.clone(),
            scriptpubkey_asm: script_asm,
            scriptpubkey_address: script_addr,
            scriptpubkey_type: script_type.to_string(),
            value,
            #[cfg(feature = "liquid")]
            valuecommitment: txout.value.commitment(),
            #[cfg(feature = "liquid")]
            asset: txout.asset.explicit(),
            #[cfg(feature = "liquid")]
            assetcommitment: txout.asset.commitment(),
            #[cfg(feature = "liquid")]
            pegout,
        }
    }
}

#[derive(Serialize)]
struct UtxoValue {
    txid: Txid,
    vout: u32,
    status: TransactionStatus,

    #[cfg(not(feature = "liquid"))]
    value: u64,

    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<u64>,

    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    valuecommitment: Option<zkp::PedersenCommitment>,

    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    asset: Option<AssetId>,

    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    assetcommitment: Option<zkp::Generator>,

    // nonces are never explicit
    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    noncecommitment: Option<zkp::PublicKey>,

    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    surjection_proof: Option<zkp::SurjectionProof>,

    #[cfg(feature = "liquid")]
    #[serde(skip_serializing_if = "Option::is_none")]
    range_proof: Option<zkp::RangeProof>,
}
impl From<Utxo> for UtxoValue {
    fn from(utxo: Utxo) -> Self {
        UtxoValue {
            txid: utxo.txid,
            vout: utxo.vout,
            status: TransactionStatus::from(utxo.confirmed),

            #[cfg(not(feature = "liquid"))]
            value: utxo.value,

            #[cfg(feature = "liquid")]
            value: utxo.value.explicit(),
            #[cfg(feature = "liquid")]
            valuecommitment: utxo.value.commitment(),
            #[cfg(feature = "liquid")]
            asset: utxo.asset.explicit(),
            #[cfg(feature = "liquid")]
            assetcommitment: utxo.asset.commitment(),
            #[cfg(feature = "liquid")]
            noncecommitment: utxo.nonce.commitment(),
            #[cfg(feature = "liquid")]
            surjection_proof: utxo.witness.surjection_proof.map(|p| *p),
            #[cfg(feature = "liquid")]
            range_proof: utxo.witness.rangeproof.map(|p| *p),
        }
    }
}

#[derive(Serialize)]
struct SpendingValue {
    spent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    txid: Option<Txid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vin: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<TransactionStatus>,
}
impl From<SpendingInput> for SpendingValue {
    fn from(spend: SpendingInput) -> Self {
        SpendingValue {
            spent: true,
            txid: Some(spend.txid),
            vin: Some(spend.vin),
            status: Some(TransactionStatus::from(spend.confirmed)),
        }
    }
}
impl Default for SpendingValue {
    fn default() -> Self {
        SpendingValue {
            spent: false,
            txid: None,
            vin: None,
            status: None,
        }
    }
}

// SEQUENTIA: never long. A Sequentia block leaves the chain whenever Bitcoin
// reorganises the block it is anchored to, whatever its depth here, and one
// Bitcoin block spans many Sequentia blocks; a status also carries its anchor's
// depth, which grows. So nothing whose answer depends on the chain is cached
// for long; only what a hash fixes is (a block by its hash, its header).
#[cfg(feature = "sequentia")]
fn ttl_by_depth(_height: Option<usize>, _query: &Query) -> u32 {
    TTL_SHORT
}

#[cfg(not(feature = "sequentia"))]
fn ttl_by_depth(height: Option<usize>, query: &Query) -> u32 {
    height.map_or(TTL_SHORT, |height| {
        if query.chain().best_height() - height >= CONF_FINAL {
            TTL_LONG
        } else {
            TTL_SHORT
        }
    })
}

fn prepare_txs(
    txs: Vec<(Transaction, Option<BlockId>)>,
    query: &Query,
    config: &Config,
) -> Vec<TransactionValue> {
    let outpoints = txs
        .iter()
        .flat_map(|(tx, _)| {
            tx.input
                .iter()
                .filter(|txin| has_prevout(txin))
                .map(|txin| txin.previous_output)
        })
        .collect();

    let prevouts = query.lookup_txos(outpoints);
    #[cfg(feature = "liquid")]
    let next_height = query.chain().tip_height().map_or(0, |h| h.saturating_add(1));

    #[cfg_attr(not(feature = "sequentia"), allow(unused_mut))]
    let mut values: Vec<TransactionValue> = txs
        .into_iter()
        .map(|(tx, blockid)| {
            TransactionValue::new(
                tx,
                blockid,
                &prevouts,
                config,
                #[cfg(feature = "liquid")]
                next_height,
            )
        })
        .collect();
    // SEQUENTIA: each confirmed status with its block's anchor and certification.
    #[cfg(feature = "sequentia")]
    for v in values.iter_mut() {
        if let Some(status) = v.status.as_mut() {
            query.add_finality(status);
        }
    }
    values
}

/// Whether a request is for the contracts decoder: `/contracts/...` or
/// `/tx/:txid/contracts`.
fn is_contract_request(path: &str) -> bool {
    let mut segments = path.split('/').skip(1);
    match (segments.next(), segments.next(), segments.next()) {
        (Some("contracts"), _, _) => true,
        (Some("tx"), Some(_), Some("contracts")) => true,
        _ => false,
    }
}

/// Bounds how many requests are answered at once: `MAX_CONCURRENT_REQUESTS`
/// in all, `MAX_CONCURRENT_CONTRACT_REQUESTS` of them contract requests.
struct RequestLimiter {
    all: Arc<Semaphore>,
    contracts: Arc<Semaphore>,
    queue_timeout: time::Duration,
}

/// A request's turn. Dropping it lets the next request in.
struct RequestPermit {
    _all: OwnedSemaphorePermit,
    _contracts: Option<OwnedSemaphorePermit>,
}

impl RequestLimiter {
    fn new(max: usize, max_contracts: usize, queue_timeout: time::Duration) -> Self {
        RequestLimiter {
            all: Arc::new(Semaphore::new(max)),
            contracts: Arc::new(Semaphore::new(max_contracts)),
            queue_timeout,
        }
    }

    /// Wait for the turn of a request for `path`; an error to answer it with
    /// if none comes in time.
    async fn acquire(&self, path: &str) -> Result<RequestPermit, HttpError> {
        let turn = async {
            // A contract request waits for one of the contract places first,
            // holding none of the others while it does.
            let contracts = if is_contract_request(path) {
                Some(Arc::clone(&self.contracts).acquire_owned().await)
            } else {
                None
            };
            let all = Arc::clone(&self.all).acquire_owned().await;
            RequestPermit {
                _all: all.expect("the semaphore is never closed"),
                _contracts: contracts.map(|c| c.expect("the semaphore is never closed")),
            }
        };
        tokio::time::timeout(self.queue_timeout, turn)
            .await
            .map_err(|_| {
                HttpError(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Server busy, try again later".to_string(),
                )
            })
    }
}

/// Answer a request on the blocking pool, once its turn comes.
async fn handle_request_in_turn(
    limiter: &RequestLimiter,
    method: Method,
    uri: hyper::Uri,
    body: Bytes,
    query: Arc<Query>,
    config: Arc<Config>,
) -> Result<Response<Full<Bytes>>, HttpError> {
    let permit = limiter.acquire(uri.path()).await?;
    tokio::task::spawn_blocking(move || {
        // Held until the answer is ready, also when the client has gone and
        // nothing waits for it: the work is still being done.
        let _permit = permit;
        handle_request(method, uri, body, &query, &config)
    })
    .await
    .unwrap_or_else(|e| {
        error!("request handler failed: {}", e);
        Err(HttpError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error".to_string(),
        ))
    })
}

fn spawn_conn(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    query: Arc<Query>,
    config: Arc<Config>,
    limiter: Arc<RequestLimiter>,
    graceful: &GracefulShutdown,
) {
    let io = TokioIo::new(stream);
    let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
        let query = Arc::clone(&query);
        let config = Arc::clone(&config);
        let limiter = Arc::clone(&limiter);

        async move {
            let method = req.method().clone();
            let uri = req.uri().clone();

            // Read request body, enforcing a size limit and a timeout
            let body_result = tokio::time::timeout(
                REQUEST_BODY_TIMEOUT,
                Limited::new(req.into_body(), MAX_BODY_SIZE).collect(),
            )
            .await;

            let resp_result = match body_result {
                Ok(Ok(collected)) => {
                    handle_request_in_turn(
                        &limiter,
                        method,
                        uri,
                        collected.to_bytes(),
                        query,
                        Arc::clone(&config),
                    )
                    .await
                }
                // Inner Err by http_body_util::Limited, either a LengthLimitError or an error by the underlying body stream
                Ok(Err(e)) if e.is::<LengthLimitError>() => Err(HttpError(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Request body too large".to_string(),
                )),
                Ok(Err(e)) => Err(HttpError(StatusCode::BAD_REQUEST, e.to_string())),
                // Outer Err by tokio::time::timeout()
                Err(_) => Err(HttpError(
                    StatusCode::REQUEST_TIMEOUT,
                    "Request timeout".to_string(),
                )),
            };

            let mut resp = resp_result.unwrap_or_else(|err| {
                warn!("{:?}", err);
                Response::builder()
                    .status(err.0)
                    .header("Content-Type", "text/plain")
                    .body(Full::new(Bytes::from(err.1)))
                    .unwrap()
            });
            if let Some(ref origins) = config.cors {
                resp.headers_mut()
                    .insert("Access-Control-Allow-Origin", origins.parse().unwrap());
            }
            Ok::<_, hyper::Error>(resp)
        }
    });

    let conn = ServerBuilder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(REQUEST_HEADER_TIMEOUT)
        .serve_connection(io, service);
    let conn = graceful.watch(conn);
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            debug!("connection error: {}", e);
        }
    });
}

#[tokio::main]
async fn run_server(config: Arc<Config>, query: Arc<Query>, rx: oneshot::Receiver<()>) {
    let addr = &config.http_addr;
    let socket_file = &config.http_socket_file;

    let graceful = GracefulShutdown::new();
    let limiter = Arc::new(RequestLimiter::new(
        MAX_CONCURRENT_REQUESTS,
        MAX_CONCURRENT_CONTRACT_REQUESTS,
        REQUEST_QUEUE_TIMEOUT,
    ));
    let mut signal = pin!(async {
        rx.await.ok();
    });

    match socket_file {
        None => {
            let socket = create_socket(&addr);
            socket.listen(511).expect("setting backlog failed");
            socket
                .set_nonblocking(true)
                .expect("set_nonblocking failed");
            let listener =
                TcpListener::from_std(socket.into()).expect("TcpListener::from_std failed");
            info!("REST server running on {}", addr);

            loop {
                tokio::select! {
                    result = listener.accept() => {
                        match result {
                            Ok((stream, _)) => {
                                // A connection already reset by its client is not worth going down for.
                                if let Err(e) = stream.set_nodelay(true) {
                                    debug!("failed to set TCP_NODELAY: {}", e);
                                }
                                spawn_conn(stream, Arc::clone(&query), Arc::clone(&config), Arc::clone(&limiter), &graceful);
                            }
                            Err(e) => warn!("accept error: {}", e),
                        }
                    }
                    _ = &mut signal => break,
                }
            }
        }
        Some(path) => {
            if let Ok(meta) = fs::metadata(&path) {
                // Cleanup socket file left by previous execution
                if meta.file_type().is_socket() {
                    fs::remove_file(path).ok();
                }
            }

            let listener = UnixListener::bind(path).expect("UnixListener::bind failed");
            info!("REST server running on unix socket {}", path.display());

            loop {
                tokio::select! {
                    result = listener.accept() => {
                        match result {
                            Ok((stream, _)) => spawn_conn(stream, Arc::clone(&query), Arc::clone(&config), Arc::clone(&limiter), &graceful),
                            Err(e) => warn!("accept error: {}", e),
                        }
                    }
                    _ = &mut signal => break,
                }
            }
        }
    }

    // Wait for all connections to shutdown gracefully
    tokio::select! {
        _ = graceful.shutdown() => {
            debug!("all connections gracefully closed");
        }
        _ = tokio::time::sleep(time::Duration::from_secs(10)) => {
            warn!("timed out waiting for connections to close");
        }
    }
}

pub fn start(config: Arc<Config>, query: Arc<Query>) -> Handle {
    let (tx, rx) = oneshot::channel::<()>();

    Handle {
        tx,
        thread: thread::spawn(move || {
            run_server(config, query, rx);
        }),
    }
}

pub struct Handle {
    tx: oneshot::Sender<()>,
    thread: thread::JoinHandle<()>,
}

impl Handle {
    pub fn stop(self) {
        self.tx.send(()).expect("failed to send shutdown signal");
        self.thread.join().expect("REST server failed");
    }
}

#[trace]
#[cfg(feature = "sequentia")]
fn parse_leaf_id(s: &str) -> Result<[u8; 32], HttpError> {
    contracts::unhex(s)
        .filter(|b| b.len() == 32 && s.bytes().all(|c| !c.is_ascii_uppercase()))
        .map(|b| {
            let mut a = [0u8; 32];
            a.copy_from_slice(&b);
            a
        })
        .ok_or_else(|| HttpError::from("Invalid leaf id: 32 bytes, lowercase hex".to_string()))
}

fn handle_request(
    method: Method,
    uri: hyper::Uri,
    body: Bytes,
    query: &Query,
    config: &Config,
) -> Result<Response<Full<Bytes>>, HttpError> {
    // TODO it looks hyper does not have routing and query parsing :(
    let path: Vec<&str> = uri.path().split('/').skip(1).collect();
    let query_params = match uri.query() {
        Some(value) => form_urlencoded::parse(&value.as_bytes())
            .into_owned()
            .collect::<HashMap<String, String>>(),
        None => HashMap::new(),
    };

    debug!("handle {:?} {:?}", method, uri);
    match (
        &method,
        path.get(0),
        path.get(1),
        path.get(2),
        path.get(3),
        path.get(4),
    ) {
        (&Method::GET, Some(&"blocks"), Some(&"tip"), Some(&"hash"), None, None) => http_message(
            StatusCode::OK,
            query.chain().best_hash().to_string(),
            TTL_SHORT,
        ),

        (&Method::GET, Some(&"blocks"), Some(&"tip"), Some(&"height"), None, None) => http_message(
            StatusCode::OK,
            query.chain().best_height().to_string(),
            TTL_SHORT,
        ),

        // SEQUENTIA: chain checkpoints / finality (getcheckpointinfo passthrough).
        #[cfg(feature = "sequentia")]
        (&Method::GET, Some(&"sequentia"), Some(&"checkpoints"), None, None, None) => {
            json_response(query.get_checkpoint_info()?, TTL_SHORT)
        }
        // SEQUENTIA: tip anchor status (getanchorstatus passthrough) — the cross-chain
        // swap reveal gate reads anchorheight + anchorstatus from here. Volatile -> TTL_SHORT.
        #[cfg(feature = "sequentia")]
        (&Method::GET, Some(&"sequentia"), Some(&"anchorstatus"), None, None, None) => {
            json_response(query.get_anchor_status()?, TTL_SHORT)
        }

        (&Method::GET, Some(&"blocks"), start_height, None, None, None) => {
            let start_height = start_height.and_then(|height| height.parse::<usize>().ok());
            blocks(&query, start_height)
        }
        (&Method::GET, Some(&"block-height"), Some(height), None, None, None) => {
            let height = height.parse::<usize>()?;
            let header = query
                .chain()
                .header_by_height(height)
                .ok_or_else(|| HttpError::not_found("Block not found".to_string()))?;
            let ttl = ttl_by_depth(Some(height), query);
            http_message(StatusCode::OK, header.hash().to_string(), ttl)
        }
        (&Method::GET, Some(&"block"), Some(hash), None, None, None) => {
            let hash = BlockHash::from_str(hash)?;
            let blockhm = query
                .chain()
                .get_block_with_meta(&hash)
                .ok_or_else(|| HttpError::not_found("Block not found".to_string()))?;
            // NOTE: /block is served purely from the index — no per-request
            // daemon RPC — so it stays fast and keeps working when the node
            // momentarily disconnects. Finality lives at /sequentia/checkpoints.
            let block_value = BlockValue::new(blockhm);
            json_response(block_value, TTL_LONG)
        }
        (&Method::GET, Some(&"block"), Some(hash), Some(&"status"), None, None) => {
            let hash = BlockHash::from_str(hash)?;
            let status = query.chain().get_block_status(&hash);
            let ttl = ttl_by_depth(status.height, query);
            // SEQUENTIA: a block on the best chain with its anchor and certification,
            // as a transaction's status carries them.
            #[cfg(feature = "sequentia")]
            if status.in_best_chain {
                let (anchor, certification) = query.block_finality(&hash);
                let mut v = serde_json::to_value(&status)?;
                if let Some(a) = anchor {
                    v["bitcoin_anchor"] = serde_json::to_value(&a)?;
                }
                if let Some(c) = certification {
                    v["certification"] = serde_json::to_value(&c)?;
                }
                return json_response(v, ttl);
            }
            json_response(status, ttl)
        }
        (&Method::GET, Some(&"block"), Some(hash), Some(&"txids"), None, None) => {
            let hash = BlockHash::from_str(hash)?;
            let txids = query
                .chain()
                .get_block_txids(&hash)
                .ok_or_else(|| HttpError::not_found("Block not found".to_string()))?;
            json_response(txids, TTL_LONG)
        }
        (&Method::GET, Some(&"block"), Some(hash), Some(&"header"), None, None) => {
            let hash = BlockHash::from_str(hash)?;
            let header = query
                .chain()
                .get_block_header(&hash)
                .ok_or_else(|| HttpError::not_found("Block not found".to_string()))?;

            let header_hex = encode::serialize_hex(&header);
            http_message(StatusCode::OK, header_hex, TTL_LONG)
        }
        (&Method::GET, Some(&"block"), Some(hash), Some(&"raw"), None, None) => {
            let hash = BlockHash::from_str(hash)?;
            let raw = query
                .chain()
                .get_block_raw(&hash)
                .ok_or_else(|| HttpError::not_found("Block not found".to_string()))?;

            Ok(Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "application/octet-stream")
                .header("Cache-Control", format!("public, max-age={:}", TTL_LONG))
                .body(Full::new(Bytes::from(raw)))
                .unwrap())
        }
        (&Method::GET, Some(&"block"), Some(hash), Some(&"txid"), Some(index), None) => {
            let hash = BlockHash::from_str(hash)?;
            let index: usize = index.parse()?;
            let txids = query
                .chain()
                .get_block_txids(&hash)
                .ok_or_else(|| HttpError::not_found("Block not found".to_string()))?;
            if index >= txids.len() {
                bail!(HttpError::not_found("tx index out of range".to_string()));
            }
            http_message(StatusCode::OK, txids[index].to_string(), TTL_LONG)
        }
        (&Method::GET, Some(&"block"), Some(hash), Some(&"txs"), start_index, None) => {
            let hash = BlockHash::from_str(hash)?;
            
            // Add lightweight validation that block exists before fetching transactions,
            // to avoid expensive lookups in case of invalid block hash
            query.chain().get_block_header(&hash)
                .ok_or_else(|| HttpError::not_found("Block not found".to_string()))?;

            let start_index = start_index
                .map_or(0u32, |el| el.parse().unwrap_or(0))
                .max(0u32) as usize;

            ensure!(
                start_index % CHAIN_TXS_PER_PAGE == 0,
                "start index must be a multiple of {}",
                CHAIN_TXS_PER_PAGE
            );

            // The BlockId would not be available for stale blocks
            let blockid = query.chain().blockid_by_hash(&hash);

            let txs = query
                .chain()
                .get_block_txs(&hash, start_index, CHAIN_TXS_PER_PAGE)?
                .into_iter()
                .map(|tx| (tx, blockid))
                .collect();

            // XXX stale blocks alway get TTL_SHORT
            let ttl = ttl_by_depth(blockid.map(|b| b.height), query);

            json_response(prepare_txs(txs, query, config), ttl)
        }
        (&Method::GET, Some(script_type @ &"address"), Some(script_str), None, None, None)
        | (&Method::GET, Some(script_type @ &"scripthash"), Some(script_str), None, None, None) => {
            let script_hash = to_scripthash(script_type, script_str, config.network_type)?;
            let stats = query.stats(&script_hash[..]);
            json_response(
                json!({
                    *script_type: script_str,
                    "chain_stats": stats.0,
                    "mempool_stats": stats.1,
                }),
                TTL_SHORT,
            )
        }
        (
            &Method::GET,
            Some(script_type @ &"address"),
            Some(script_str),
            Some(&"txs"),
            None,
            None,
        )
        | (
            &Method::GET,
            Some(script_type @ &"scripthash"),
            Some(script_str),
            Some(&"txs"),
            None,
            None,
        ) => {
            let script_hash = to_scripthash(script_type, script_str, config.network_type)?;

            let mut txs = vec![];

            txs.extend(
                query
                    .mempool()
                    .history(&script_hash[..], MAX_MEMPOOL_TXS)
                    .into_iter()
                    .map(|tx| (tx, None)),
            );

            txs.extend(
                query
                    .chain()
                    .history(&script_hash[..], None, CHAIN_TXS_PER_PAGE)
                    .into_iter()
                    .map(|(tx, blockid)| (tx, Some(blockid))),
            );

            json_response(prepare_txs(txs, query, config), TTL_SHORT)
        }

        (
            &Method::GET,
            Some(script_type @ &"address"),
            Some(script_str),
            Some(&"txs"),
            Some(&"chain"),
            last_seen_txid,
        )
        | (
            &Method::GET,
            Some(script_type @ &"scripthash"),
            Some(script_str),
            Some(&"txs"),
            Some(&"chain"),
            last_seen_txid,
        ) => {
            let script_hash = to_scripthash(script_type, script_str, config.network_type)?;
            let last_seen_txid = last_seen_txid.and_then(|txid| Txid::from_str(txid).ok());

            let txs = query
                .chain()
                .history(
                    &script_hash[..],
                    last_seen_txid.as_ref(),
                    CHAIN_TXS_PER_PAGE,
                )
                .into_iter()
                .map(|(tx, blockid)| (tx, Some(blockid)))
                .collect();

            json_response(prepare_txs(txs, query, config), TTL_SHORT)
        }
        (
            &Method::GET,
            Some(script_type @ &"address"),
            Some(script_str),
            Some(&"txs"),
            Some(&"mempool"),
            None,
        )
        | (
            &Method::GET,
            Some(script_type @ &"scripthash"),
            Some(script_str),
            Some(&"txs"),
            Some(&"mempool"),
            None,
        ) => {
            let script_hash = to_scripthash(script_type, script_str, config.network_type)?;

            let txs = query
                .mempool()
                .history(&script_hash[..], MAX_MEMPOOL_TXS)
                .into_iter()
                .map(|tx| (tx, None))
                .collect();

            json_response(prepare_txs(txs, query, config), TTL_SHORT)
        }

        (
            &Method::GET,
            Some(script_type @ &"address"),
            Some(script_str),
            Some(&"utxo"),
            None,
            None,
        )
        | (
            &Method::GET,
            Some(script_type @ &"scripthash"),
            Some(script_str),
            Some(&"utxo"),
            None,
            None,
        ) => {
            let script_hash = to_scripthash(script_type, script_str, config.network_type)?;
            let utxos: Vec<UtxoValue> = query
                .utxo(&script_hash[..])?
                .into_iter()
                .map(UtxoValue::from)
                .collect();
            // XXX paging?
            json_response(utxos, TTL_SHORT)
        }
        (&Method::GET, Some(&"address-prefix"), Some(prefix), None, None, None) => {
            if !config.address_search {
                return Err(HttpError::from("address search disabled".to_string()));
            }
            let results = query.chain().address_search(prefix, ADDRESS_SEARCH_LIMIT);
            json_response(results, TTL_SHORT)
        }
        (&Method::GET, Some(&"tx"), Some(hash), None, None, None) => {
            let hash = Txid::from_str(hash)?;
            let tx = query
                .lookup_txn(&hash)
                .ok_or_else(|| HttpError::not_found("Transaction not found".to_string()))?;
            let blockid = query.chain().tx_confirming_block(&hash);
            let ttl = ttl_by_depth(blockid.as_ref().map(|b| b.height), query);

            let tx = prepare_txs(vec![(tx, blockid)], query, config).remove(0);

            json_response(tx, ttl)
        }
        (&Method::GET, Some(&"tx"), Some(hash), Some(out_type @ &"hex"), None, None)
        | (&Method::GET, Some(&"tx"), Some(hash), Some(out_type @ &"raw"), None, None) => {
            let hash = Txid::from_str(hash)?;
            let rawtx = query
                .lookup_raw_txn(&hash)
                .ok_or_else(|| HttpError::not_found("Transaction not found".to_string()))?;

            let (content_type, body) = match *out_type {
                "raw" => ("application/octet-stream", Bytes::from(rawtx)),
                "hex" => ("text/plain", Bytes::from(rawtx.to_lower_hex_string())),
                _ => unreachable!(),
            };
            let ttl = ttl_by_depth(query.get_tx_status(&hash).block_height, query);

            Ok(Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", content_type)
                .header("Cache-Control", format!("public, max-age={:}", ttl))
                .body(Full::new(body))
                .unwrap())
        }
        // SEQUENTIA: the contract inputs of a transaction, decoded, and the
        // outputs that carry their contracts on (elements/contracts.rs).
        #[cfg(feature = "sequentia")]
        (&Method::GET, Some(&"tx"), Some(hash), Some(&"contracts"), None, None) => {
            let hash = Txid::from_str(hash)?;
            let j = contracts::api::tx_contracts(query, &hash)
                .ok_or_else(|| HttpError::not_found("Transaction not found".to_string()))?;
            let ttl = ttl_by_depth(query.get_tx_status(&hash).block_height, query);
            json_response((*j).clone(), ttl.min(TTL_SHORT))
        }
        // SEQUENTIA: the contract templates this indexer names spends by.
        #[cfg(feature = "sequentia")]
        (&Method::GET, Some(&"contracts"), Some(&"templates"), None, None, None) => {
            json_response(contracts::api::templates_json(), TTL_SHORT)
        }
        // SEQUENTIA: the spends of a revealed leaf (a Simplicity commitment
        // root, or a tapscript leaf hash), from the contract index.
        #[cfg(feature = "sequentia")]
        (&Method::GET, Some(&"contracts"), Some(leaf), Some(&"spends"), None, None) => {
            let leaf = parse_leaf_id(leaf)?;
            let limit = query_params
                .get("limit")
                .and_then(|l| l.parse::<usize>().ok())
                .unwrap_or(200)
                .clamp(1, contracts::api::MAX_PAGE);
            let after = match query_params.get("after") {
                Some(c) => Some(
                    contracts::api::parse_spend_cursor(&leaf, c)
                        .ok_or_else(|| HttpError::from("Invalid cursor".to_string()))?,
                ),
                None => None,
            };
            json_response(contracts::api::spends_json(query, &leaf, after.as_deref(), limit), TTL_SHORT)
        }
        // SEQUENTIA: one contract instance, by its commitment root and its
        // parameters: its spends in order, its state after each, its coins now.
        #[cfg(feature = "sequentia")]
        (&Method::GET, Some(&"contracts"), Some(leaf), Some(&"instance"), Some(key), None) => {
            let leaf = parse_leaf_id(leaf)?;
            if key.is_empty() || key.len() > 8192 || !key.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) {
                return Err(HttpError::from("Invalid instance parameters".to_string()));
            }
            let j = contracts::api::instance_json(query, &leaf, key)
                .ok_or_else(|| HttpError::not_found("No spend of this instance is indexed".to_string()))?;
            json_response(j, TTL_SHORT)
        }

        (&Method::GET, Some(&"tx"), Some(hash), Some(&"status"), None, None) => {
            let hash = Txid::from_str(hash)?;
            #[cfg(not(feature = "sequentia"))]
            let status = query.get_tx_status(&hash);
            #[cfg(feature = "sequentia")]
            let status = query.get_tx_status_with_finality(&hash);
            let ttl = ttl_by_depth(status.block_height, query);
            json_response(status, ttl)
        }

        (&Method::GET, Some(&"tx"), Some(hash), Some(&"merkle-proof"), None, None) => {
            let hash = Txid::from_str(hash)?;
            let blockid = query.chain().tx_confirming_block(&hash).ok_or_else(|| {
                HttpError::not_found("Transaction not found or is unconfirmed".to_string())
            })?;
            let (merkle, pos) =
                electrum_merkle::get_tx_merkle_proof(query.chain(), &hash, &blockid.hash)?;
            let merkle: Vec<String> = merkle.into_iter().map(|txid| txid.to_string()).collect();
            let ttl = ttl_by_depth(Some(blockid.height), query);
            json_response(
                json!({ "block_height": blockid.height, "merkle": merkle, "pos": pos }),
                ttl,
            )
        }
        #[cfg(not(feature = "liquid"))]
        (&Method::GET, Some(&"tx"), Some(hash), Some(&"merkleblock-proof"), None, None) => {
            let hash = Txid::from_str(hash)?;

            let merkleblock = query.chain().get_merkleblock_proof(&hash).ok_or_else(|| {
                HttpError::not_found("Transaction not found or is unconfirmed".to_string())
            })?;

            let height = query
                .chain()
                .height_by_hash(&merkleblock.header.block_hash());

            http_message(
                StatusCode::OK,
                encode::serialize_hex(&merkleblock),
                ttl_by_depth(height, query),
            )
        }
        (&Method::GET, Some(&"tx"), Some(hash), Some(&"outspend"), Some(index), None) => {
            let hash = Txid::from_str(hash)?;
            let outpoint = OutPoint {
                txid: hash,
                vout: index.parse::<u32>()?,
            };
            #[cfg_attr(not(feature = "sequentia"), allow(unused_mut))]
            let mut spend = query
                .lookup_spend(&outpoint)
                .map_or_else(SpendingValue::default, SpendingValue::from);
            #[cfg(feature = "sequentia")]
            if let Some(status) = spend.status.as_mut() {
                query.add_finality(status);
            }
            let ttl = ttl_by_depth(
                spend
                    .status
                    .as_ref()
                    .and_then(|ref status| status.block_height),
                query,
            );
            json_response(spend, ttl)
        }
        (&Method::GET, Some(&"tx"), Some(hash), Some(&"outspends"), None, None) => {
            let hash = Txid::from_str(hash)?;
            let tx = query
                .lookup_txn(&hash)
                .ok_or_else(|| HttpError::not_found("Transaction not found".to_string()))?;
            #[cfg_attr(not(feature = "sequentia"), allow(unused_mut))]
            let mut spends: Vec<SpendingValue> = query
                .lookup_tx_spends(&tx)
                .into_iter()
                .map(|spend| spend.map_or_else(SpendingValue::default, SpendingValue::from))
                .collect();
            #[cfg(feature = "sequentia")]
            for status in spends.iter_mut().filter_map(|s| s.status.as_mut()) {
                query.add_finality(status);
            }
            // @TODO long ttl if all outputs are either spent long ago or unspendable
            json_response(spends, TTL_SHORT)
        }
        (&Method::GET, Some(&"broadcast"), None, None, None, None)
        | (&Method::POST, Some(&"tx"), None, None, None, None) => {
            // accept both POST and GET for backward compatibility.
            // GET will eventually be removed in favor of POST.
            let txhex = match method {
                Method::POST => String::from_utf8(body.to_vec())?,
                Method::GET => query_params
                    .get("tx")
                    .cloned()
                    .ok_or_else(|| HttpError::from("Missing tx".to_string()))?,
                _ => return http_message(StatusCode::METHOD_NOT_ALLOWED, "Invalid method", 0),
            };
            let txid = query.broadcast_raw(&txhex)?;
            http_message(StatusCode::OK, txid.to_string(), 0)
        }
        (&Method::POST, Some(&"txs"), Some(&"package"), None, None, None) => {
            let txhexes: Vec<String> =
                serde_json::from_str(String::from_utf8(body.to_vec())?.as_str())?;

            if txhexes.len() > 25 {
                Result::Err(HttpError::from(
                    "Exceeded maximum of 25 transactions".to_string(),
                ))?
            }

            let maxfeerate = query_params
                .get("maxfeerate")
                .map(|s| {
                    s.parse::<f64>()
                        .map_err(|_| HttpError::from("Invalid maxfeerate".to_string()))
                })
                .transpose()?;

            let maxburnamount = query_params
                .get("maxburnamount")
                .map(|s| {
                    s.parse::<f64>()
                        .map_err(|_| HttpError::from("Invalid maxburnamount".to_string()))
                })
                .transpose()?;

            // pre-checks
            txhexes.iter().enumerate().try_for_each(|(index, txhex)| {
                // each transaction must be of reasonable size
                // (more than 60 bytes, within 400kWU standardness limit)
                if !(120..800_000).contains(&txhex.len()) {
                    Result::Err(HttpError::from(format!(
                        "Invalid transaction size for item {}",
                        index
                    )))
                } else {
                    // must be a valid hex string
                    HexToBytesIter::new(txhex)
                        .map_err(|_| {
                            HttpError::from(format!("Invalid transaction hex for item {}", index))
                        })?
                        .filter(|r| r.is_err())
                        .next()
                        .transpose()
                        .map_err(|_| {
                            HttpError::from(format!("Invalid transaction hex for item {}", index))
                        })
                        .map(|_| ())
                }
            })?;

            let result = query
                .submit_package(txhexes, maxfeerate, maxburnamount)
                .map_err(|err| HttpError::from(err.description().to_string()))?;

            json_response(result, TTL_SHORT)
        }

        (&Method::GET, Some(&"mempool"), None, None, None, None) => {
            json_response(query.mempool().backlog_stats(), TTL_SHORT)
        }
        (&Method::GET, Some(&"mempool"), Some(&"txids"), None, None, None) => {
            json_response(query.mempool().txids(), TTL_SHORT)
        }
        (&Method::GET, Some(&"mempool"), Some(&"recent"), None, None, None) => {
            let mempool = query.mempool();
            let recent = mempool.recent_txs_overview();
            json_response(recent, TTL_MEMPOOL_RECENT)
        }

        (&Method::GET, Some(&"fee-estimates"), None, None, None, None) => {
            json_response(query.estimate_fee_map(), TTL_SHORT)
        }

        #[cfg(feature = "liquid")]
        (&Method::GET, Some(&"assets"), Some(&"registry"), None, None, None) => {
            let start_index: usize = query_params
                .get("start_index")
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);

            let limit: usize = query_params
                .get("limit")
                .and_then(|n| n.parse().ok())
                .map(|n: usize| n.min(ASSETS_MAX_PER_PAGE))
                .unwrap_or(ASSETS_PER_PAGE);

            let sorting = AssetSorting::from_query_params(&query_params)?;

            let (total_num, assets) = query.list_registry_assets(start_index, limit, sorting)?;

            Ok(Response::builder()
                // Disable caching because we don't currently support caching with query string params
                .header("Cache-Control", "no-store")
                .header("Content-Type", "application/json")
                .header("X-Total-Results", total_num.to_string())
                .body(Full::new(Bytes::from(serde_json::to_string(&assets)?)))
                .unwrap())
        }

        #[cfg(feature = "liquid")]
        (&Method::GET, Some(&"asset"), Some(asset_str), None, None, None) => {
            let asset_id = AssetId::from_str(asset_str)?;
            let asset_entry = query
                .lookup_asset(&asset_id)?
                .ok_or_else(|| HttpError::not_found("Asset id not found".to_string()))?;

            json_response(asset_entry, TTL_SHORT)
        }

        #[cfg(feature = "liquid")]
        (&Method::GET, Some(&"asset"), Some(asset_str), Some(&"txs"), None, None) => {
            let asset_id = AssetId::from_str(asset_str)?;

            let mut txs = vec![];

            txs.extend(
                query
                    .mempool()
                    .asset_history(&asset_id, MAX_MEMPOOL_TXS)
                    .into_iter()
                    .map(|tx| (tx, None)),
            );

            txs.extend(
                query
                    .chain()
                    .asset_history(&asset_id, None, CHAIN_TXS_PER_PAGE)
                    .into_iter()
                    .map(|(tx, blockid)| (tx, Some(blockid))),
            );

            json_response(prepare_txs(txs, query, config), TTL_SHORT)
        }

        #[cfg(feature = "liquid")]
        (
            &Method::GET,
            Some(&"asset"),
            Some(asset_str),
            Some(&"txs"),
            Some(&"chain"),
            last_seen_txid,
        ) => {
            let asset_id = AssetId::from_str(asset_str)?;
            let last_seen_txid = last_seen_txid.and_then(|txid| Txid::from_str(txid).ok());

            let txs = query
                .chain()
                .asset_history(&asset_id, last_seen_txid.as_ref(), CHAIN_TXS_PER_PAGE)
                .into_iter()
                .map(|(tx, blockid)| (tx, Some(blockid)))
                .collect();

            json_response(prepare_txs(txs, query, config), TTL_SHORT)
        }

        #[cfg(feature = "liquid")]
        (&Method::GET, Some(&"asset"), Some(asset_str), Some(&"txs"), Some(&"mempool"), None) => {
            let asset_id = AssetId::from_str(asset_str)?;

            let txs = query
                .mempool()
                .asset_history(&asset_id, MAX_MEMPOOL_TXS)
                .into_iter()
                .map(|tx| (tx, None))
                .collect();

            json_response(prepare_txs(txs, query, config), TTL_SHORT)
        }

        #[cfg(feature = "liquid")]
        (&Method::GET, Some(&"asset"), Some(asset_str), Some(&"supply"), param, None) => {
            let asset_id = AssetId::from_str(asset_str)?;
            let asset_entry = query
                .lookup_asset(&asset_id)?
                .ok_or_else(|| HttpError::not_found("Asset id not found".to_string()))?;

            let supply = asset_entry
                .supply()
                .ok_or_else(|| HttpError::from("Asset supply is blinded".to_string()))?;
            let precision = asset_entry.precision();

            if param == Some(&"decimal") && precision > 0 {
                let supply_dec = supply as f64 / 10u32.pow(precision.into()) as f64;
                http_message(StatusCode::OK, supply_dec.to_string(), TTL_SHORT)
            } else {
                http_message(StatusCode::OK, supply.to_string(), TTL_SHORT)
            }
        }

        _ => Err(HttpError::not_found(format!(
            "endpoint does not exist {:?}",
            uri.path()
        ))),
    }
}

fn http_message<T>(
    status: StatusCode,
    message: T,
    ttl: u32,
) -> Result<Response<Full<Bytes>>, HttpError>
where
    T: Into<Bytes>,
{
    Ok(Response::builder()
        .status(status)
        .header("Content-Type", "text/plain")
        .header("Cache-Control", format!("public, max-age={:}", ttl))
        .body(Full::new(message.into()))
        .unwrap())
}

fn json_response<T: Serialize>(value: T, ttl: u32) -> Result<Response<Full<Bytes>>, HttpError> {
    let value = serde_json::to_string(&value)?;
    Ok(Response::builder()
        .header("Content-Type", "application/json")
        .header("Cache-Control", format!("public, max-age={:}", ttl))
        .body(Full::new(Bytes::from(value)))
        .unwrap())
}

#[trace]
fn blocks(query: &Query, start_height: Option<usize>) -> Result<Response<Full<Bytes>>, HttpError> {
    let mut values = Vec::new();
    let mut current_hash = match start_height {
        Some(height) => *query
            .chain()
            .header_by_height(height)
            .ok_or_else(|| HttpError::not_found("Block not found".to_string()))?
            .hash(),
        None => query.chain().best_hash(),
    };

    let zero = [0u8; 32];
    for _ in 0..BLOCK_LIMIT {
        let blockhm = query
            .chain()
            .get_block_with_meta(&current_hash)
            .ok_or_else(|| HttpError::not_found("Block not found".to_string()))?;
        current_hash = blockhm.header_entry.header().prev_blockhash;

        #[allow(unused_mut)]
        let mut value = BlockValue::new(blockhm);

        #[cfg(feature = "liquid")]
        {
            // exclude ExtData in block list view
            value.ext = None;
        }
        values.push(value);

        if current_hash[..] == zero[..] {
            break;
        }
    }
    json_response(values, TTL_SHORT)
}

fn to_scripthash(
    script_type: &str,
    script_str: &str,
    network: Network,
) -> Result<FullHash, HttpError> {
    match script_type {
        "address" => address_to_scripthash(script_str, network),
        "scripthash" => parse_scripthash(script_str),
        _ => bail!("Invalid script type".to_string()),
    }
}

fn address_to_scripthash(addr: &str, network: Network) -> Result<FullHash, HttpError> {
    #[cfg(not(feature = "liquid"))]
    let addr = address::Address::from_str(addr)?;
    #[cfg(feature = "liquid")]
    let addr = address::Address::parse_with_params(addr, network.address_params())?;

    #[cfg(not(feature = "liquid"))]
    let is_expected_net = addr.is_valid_for_network(network.into());

    #[cfg(feature = "liquid")]
    let is_expected_net = addr.params == network.address_params();

    if !is_expected_net {
        bail!(HttpError::from("Address on invalid network".to_string()))
    }

    #[cfg(not(feature = "liquid"))]
    let addr = addr.assume_checked();

    Ok(compute_script_hash(&addr.script_pubkey()))
}

fn parse_scripthash(scripthash: &str) -> Result<FullHash, HttpError> {
    FullHash::from_hex(scripthash).map_err(|_| HttpError::from("Invalid scripthash".to_string()))
}

#[derive(Debug)]
struct HttpError(StatusCode, String);

impl HttpError {
    fn not_found(msg: String) -> Self {
        HttpError(StatusCode::NOT_FOUND, msg)
    }
}

impl From<String> for HttpError {
    fn from(msg: String) -> Self {
        HttpError(StatusCode::BAD_REQUEST, msg)
    }
}
impl From<ParseIntError> for HttpError {
    fn from(_e: ParseIntError) -> Self {
        //HttpError::from(e.description().to_string())
        HttpError::from("Invalid number".to_string())
    }
}
impl From<HashError> for HttpError {
    fn from(_e: HashError) -> Self {
        //HttpError::from(e.description().to_string())
        HttpError::from("Invalid hash string".to_string())
    }
}
impl From<hex::HexToBytesError> for HttpError {
    fn from(_e: hex::HexToBytesError) -> Self {
        //HttpError::from(e.description().to_string())
        HttpError::from("Invalid hex string".to_string())
    }
}
impl From<hex::HexToArrayError> for HttpError {
    fn from(_e: hex::HexToArrayError) -> Self {
        //HttpError::from(e.description().to_string())
        HttpError::from("Invalid hex string".to_string())
    }
}
impl From<errors::Error> for HttpError {
    fn from(e: errors::Error) -> Self {
        warn!("errors::Error: {:?}", e);
        match e.description().to_string().as_ref() {
            "getblock RPC error: {\"code\":-5,\"message\":\"Block not found\"}" => {
                HttpError::not_found("Block not found".to_string())
            }
            _ => HttpError::from(e.to_string()),
        }
    }
}
impl From<serde_json::Error> for HttpError {
    fn from(e: serde_json::Error) -> Self {
        HttpError::from(e.to_string())
    }
}
impl From<encode::Error> for HttpError {
    fn from(e: encode::Error) -> Self {
        HttpError::from(e.to_string())
    }
}
impl From<std::string::FromUtf8Error> for HttpError {
    fn from(e: std::string::FromUtf8Error) -> Self {
        HttpError::from(e.to_string())
    }
}

#[cfg(not(feature = "liquid"))]
impl From<address::ParseError> for HttpError {
    fn from(e: address::ParseError) -> Self {
        HttpError::from(e.to_string())
    }
}

#[cfg(feature = "liquid")]
impl From<address::AddressError> for HttpError {
    fn from(e: address::AddressError) -> Self {
        HttpError::from(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use crate::rest::{is_contract_request, HttpError, RequestLimiter};
    use hyper::StatusCode;
    use serde_json::Value;
    use std::collections::HashMap;
    use std::time::Duration;

    #[test]
    fn test_is_contract_request() {
        for path in [
            "/contracts/templates",
            "/contracts/00ff/spends",
            "/contracts/00ff/instance/abcd",
            "/contracts",
            "/tx/00ff/contracts",
        ]
        .iter()
        {
            assert!(is_contract_request(path), "{}", path);
        }
        for path in [
            "/",
            "/tx/00ff",
            "/tx/00ff/status",
            "/tx/contracts",
            "/blocks/tip/height",
            "/address/contracts/txs",
            "/block/00ff/contracts",
            "contracts",
        ]
        .iter()
        {
            assert!(!is_contract_request(path), "{}", path);
        }
    }

    #[tokio::test]
    async fn test_contract_requests_do_not_crowd_out_the_rest() {
        let limiter = RequestLimiter::new(3, 1, Duration::from_millis(50));

        // One contract request is being answered: the next waits, and is told
        // the server is busy when its turn does not come ...
        let contract = limiter.acquire("/contracts/00ff/spends").await.unwrap();
        let busy = limiter.acquire("/tx/00ff/contracts").await.err().unwrap();
        assert_eq!(busy.0, StatusCode::SERVICE_UNAVAILABLE);
        // ... while other requests are answered, up to the limit on them all
        // (the contract request counts towards it) ...
        let first = limiter.acquire("/tx/00ff").await.unwrap();
        let second = limiter.acquire("/blocks/tip/height").await.unwrap();
        let busy = limiter.acquire("/tx/00ff/status").await.err().unwrap();
        assert_eq!(busy.0, StatusCode::SERVICE_UNAVAILABLE);
        // ... and a contract request that waited held none of their places.
        assert_eq!(limiter.all.available_permits(), 0);
        drop(first);
        assert_eq!(limiter.all.available_permits(), 1);

        // Its turn comes when the one before it is done.
        drop(contract);
        let contract = limiter.acquire("/tx/00ff/contracts").await.unwrap();
        drop((contract, second));
        assert_eq!(limiter.all.available_permits(), 3);
        assert_eq!(limiter.contracts.available_permits(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn test_a_waiting_request_takes_the_place_that_frees() {
        let limiter = std::sync::Arc::new(RequestLimiter::new(1, 1, Duration::from_secs(30)));
        let held = limiter.acquire("/tx/00ff").await.unwrap();

        // The answer is worked out on the blocking pool, holding its place
        // until it is done; the request behind it waits meanwhile, without
        // holding up the thread that serves them both.
        let (release, released) = std::sync::mpsc::channel::<()>();
        let work = tokio::task::spawn_blocking(move || {
            let _held = held;
            released.recv().unwrap();
        });
        let waiting = {
            let limiter = std::sync::Arc::clone(&limiter);
            tokio::spawn(async move { limiter.acquire("/tx/00ff").await.map(|_| ()) })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());

        release.send(()).unwrap();
        work.await.unwrap();
        assert!(waiting.await.unwrap().is_ok());
    }

    #[test]
    fn test_parse_query_param() {
        let mut query_params = HashMap::new();

        query_params.insert("limit", "10");
        let limit = query_params
            .get("limit")
            .map_or(10u32, |el| el.parse().unwrap_or(10u32))
            .min(30u32);
        assert_eq!(10, limit);

        query_params.insert("limit", "100");
        let limit = query_params
            .get("limit")
            .map_or(10u32, |el| el.parse().unwrap_or(10u32))
            .min(30u32);
        assert_eq!(30, limit);

        query_params.insert("limit", "5");
        let limit = query_params
            .get("limit")
            .map_or(10u32, |el| el.parse().unwrap_or(10u32))
            .min(30u32);
        assert_eq!(5, limit);

        query_params.insert("limit", "aaa");
        let limit = query_params
            .get("limit")
            .map_or(10u32, |el| el.parse().unwrap_or(10u32))
            .min(30u32);
        assert_eq!(10, limit);

        query_params.remove("limit");
        let limit = query_params
            .get("limit")
            .map_or(10u32, |el| el.parse().unwrap_or(10u32))
            .min(30u32);
        assert_eq!(10, limit);
    }

    #[test]
    fn test_parse_value_param() {
        let v: Value = json!({ "confirmations": 10 });

        let confirmations = v
            .get("confirmations")
            .and_then(|el| el.as_u64())
            .ok_or(HttpError::from(
                "confirmations absent or not a u64".to_string(),
            ))
            .unwrap();

        assert_eq!(10, confirmations);

        let err = v
            .get("notexist")
            .and_then(|el| el.as_u64())
            .ok_or(HttpError::from("notexist absent or not a u64".to_string()));

        assert!(err.is_err());
    }
}
