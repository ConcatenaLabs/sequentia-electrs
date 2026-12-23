# Sequentia changes vs upstream

This document lists exactly what this fork changes relative to its upstreams.
It was produced from a full file diff against both upstream code bases on
2026-07-08 and replaces the original porting log.

Upstream provenance (vendored; the upstream `.git` directories were removed):

- `electrs/` - fork of `github.com/Blockstream/electrs`
  @ `c7956023c3bf2cb3ac8076a4f65ebdf14b509513`
- `rust-elements/` - the `elements` crate `0.26.1` from crates.io

Everything Sequentia-specific is gated behind a `sequentia` cargo feature in
both crates, so a featureless build remains plain Bitcoin electrs and a
`--features liquid` build remains Liquid-compatible.

## Why the fork exists: two serialization deltas

electrs decodes all blocks and transactions through `rust-elements`
(`elements::encode::deserialize`), both from the node's `blk*.dat` files
(`electrs/src/new_index/fetch.rs`) and over RPC (`electrs/src/daemon.rs`).
Sequentia (an Elements fork) changes the wire format in two places, so stock
rust-elements 0.26.1 misparses Sequentia data:

1. **Block header: a 36-byte Bitcoin anchor.** Sequentia inserts
   `m_anchor_height` (u32) + `m_anchor_hash` (32 bytes) between the Elements
   `height` field and the signed-block proof
   (`src/primitives/block.h` in the
   [Sequentia node](https://github.com/ConcatenaLabs/Sequentia)):

   ```
   version, prev_blockhash, merkle_root, time,
   height,                    # Elements already has this
   m_anchor_height (u32),     # SEQUENTIA: inserted here ...
   m_anchor_hash   (32 bytes) # SEQUENTIA: ... before the proof
   proof { challenge: script, solution: script }
   ```

   The block hash commits to everything including the anchor but excluding the
   proof `solution` (exactly as Elements already excludes the solution).
   Without the fix, headers misparse and every computed block hash is wrong.

2. **Asset issuance: an extra denomination byte.** Sequentia's
   `CAssetIssuance` serializes one extra `uint8_t nDenomination` (default 8,
   the asset's decimal precision) after `inflation_keys`. It is present
   whenever an input carries an issuance, including the genesis policy-asset
   issuance, where stock rust-elements loses byte alignment and fails with
   `InvalidConfidentialPrefix(0x02)`.

## Changes in `rust-elements/`

- `Cargo.toml`: adds the empty `sequentia` feature.
- `src/block.rs`: `BlockHeader` gains
  `pub bitcoin_anchor: Option<(u32, BlockHash)>`. Under
  `#[cfg(feature = "sequentia")]` the 36 anchor bytes are read and written
  after `height` in all three places that must agree byte-for-byte with the
  node: `consensus_decode`, `consensus_encode`, and `block_hash` (the anchor
  is committed in the hash; the solution stays excluded). Non-sequentia
  builds keep the field as `None` and the wire format unchanged.
- `src/transaction.rs`: `AssetIssuance` gains a feature-gated
  `denomination: u8` (default 8), with hand-written `Encodable`/`Decodable`
  impls that place it after `inflation_keys`, byte-for-byte matching
  Sequentia's `CAssetIssuance`.
- `src/address.rs`: adds `AddressParams::SEQUENTIA_TESTNET`. Sequentia
  addresses are Bitcoin-testnet-identical (p2pkh 111, p2sh 196, bech32 HRP
  `tb`); confidential addresses are opt-in with blech32 HRP `tsqb` and
  blinded prefix 70. (Sequentia is transparent by default; confidentiality is
  opt-in, the reverse of Liquid.)
- `src/pset/map/input.rs`: PSET has no denomination field, so conversion to
  `AssetIssuance` defaults `denomination` to 8 under the feature.
- `src/block.rs` + `src/lib.rs`: `BITCOIN_ANCHOR`, a process-wide switch
  (default on) that says whether headers carry the anchor: a Sequentia node
  serializes it only when its chain sets `-con_bitcoin_anchor`, which every
  public chain does and a regtest harness chain does not. Decoding reads the
  anchor when the switch is on; encoding and the block hash write it when the
  header has one.

## Changes in `electrs/`

- `Cargo.toml`: adds `sequentia = ["liquid", "elements/sequentia"]` (the
  Sequentia build is the Elements code path plus the decoder feature) and a
  `[patch.crates-io]` entry pointing `elements` at `../rust-elements`.
- `src/chain.rs`: adds `Network::SequentiaTestnet` (CLI name
  `sequentiatest`): p2p magic `0xe0ba01ef` (the node's `chain=test`
  `pchMessageStart`), `AddressParams::SEQUENTIA_TESTNET`, the chain's policy
  asset as native asset, no pegged asset (Sequentia has no peg), and
  `SEQUENTIA_TESTNET_GENESIS` = the 2026-07-05 re-genesis hash
  `ddd11d54c87a2bd94400fd31ce05d8e1110bb4b78e7103f738342086fc4ea92e`, used
  for Electrum server discovery (`src/electrum/server.rs`).
- `src/config.rs`: default ports for `sequentiatest` (REST `3003`, Electrum
  RPC `51402`, monitoring `44424`) and the daemon block-directory mapping
  (`chain=test` stores blocks under the `testnet3/` datadir subdirectory).
  SequentiaTestnet does not index a Bitcoin parent inside this process; the
  parent chain gets its own featureless electrs instance.
- `src/elements/asset.rs`: `NATIVE_ASSET_ID_SEQUENTIA_TESTNET =
  c8eccacf0953e1931cd31e434d8319101cc36e6c38b0e2104d8687552fae3e40`, the
  chain's policy asset (verified against the live chain's genesis issuance).
- `src/util/transaction.rs`: `SEQUENTIA_INITIAL_ISSUANCE_PREVOUT =
  c699280e...`; the genesis policy-asset issuance spends a fabricated
  outpoint that is not a real UTXO, so prevout lookup must skip it (mirrors
  upstream's Liquid `*_INITIAL_ISSUANCE_PREVOUT` handling). Verified: the
  live chain's genesis issuance reports exactly this `issuance_prevout`.
- `src/daemon.rs`: two node-RPC passthroughs, `get_checkpoint_info`
  (`getcheckpointinfo`) and `get_anchor_status` (`getanchorstatus`).
- `src/new_index/query.rs`: exposes the two passthroughs and adds
  `list_issued_assets`: when no curated asset-metadata DB is configured, the
  `/assets/registry` endpoint enumerates every on-chain issued asset by
  scanning the issuance index (sorted by asset id for stable pagination; the
  policy asset is included since it is itself a genesis issuance).
- `src/new_index/mempool.rs`: the recent-transaction summary
  (`GET /mempool/recent`) gains per-asset explicit output totals
  (`out_values`), a `confidential` flag, and the actual `fee_asset`. On an
  any-asset chain a single native "value" cannot summarize a transaction and
  the fee is not necessarily paid in the policy asset (Sequentia's open fee
  market allows fees in any accepted asset).
- `Cargo.toml`: the `sequentia` feature also pulls in `sequentia-contracts`
  (pinned by commit; the contracts toolchain, which pins the SimplicityHL
  compiler and holds the descriptor reader) and `ureq` (a plain-HTTP client for
  the registry).
- `src/config.rs`: `--contract-registry-url` and `--no-bitcoin-anchor` (which
  clears `elements::BITCOIN_ANCHOR`). `src/bin/electrs.rs` starts the registry
  reader.
- `src/new_index/schema.rs`: `index_transaction` also writes the contract
  index rows (`K{leaf id}{height}{txid}{vin}`), so they are undone and redone
  with the block's other history rows.
- `src/elements/contracts.rs`: the contract index, the template store kept in
  step with the registry, the decoder (budget and cost, witness values named by
  walking the compiled program beside the revealed one, terms and state, the
  spending path, tapscript leaves matched against templates, successors found
  by recomputing the output from a new state) and the API behind the routes
  below. Its unit tests decode transactions recorded on regtest
  (`tests/fixtures/contracts/`).
- `src/rest.rs`: `GET /tx/:txid/contracts`, `GET /contracts/templates`,
  `GET /contracts/:leaf_id/spends`, `GET /contracts/:leaf_id/instance/:params`.
- `tests/regtest/contract_index_reorg.py`: the contract index across an
  anchor-driven reorganisation, on a local parent and anchored chain.
- `src/elements/finality.rs`, `src/util/transaction.rs`,
  `src/new_index/query.rs`, `src/new_index/schema.rs`, `src/daemon.rs`: a
  confirmed `TransactionStatus` gains `bitcoin_anchor {height, hash, depth}`
  (from the indexed headers; depth counted against the newest block's anchor)
  and `certification {certified, signers, quorum}` (the node's
  `getblockheader` `poscertified`/`poscountersigs`/`posquorum`, asked once per
  block with a single reconnect attempt so a request never waits for a node
  that is down, kept once the quorum is known).
- `src/rest.rs`: every transaction status the REST API returns carries them,
  and `GET /block/:hash/status` does for a block on the best chain. A
  transaction's `fee` is the amount in its fee output's asset, named in
  `fee_asset` (`fees` lists each asset when there are several); upstream's
  `fee` counts the policy asset only. `ttl_by_depth` never returns the
  five-year TTL: a Sequentia block can leave the chain at any depth when
  Bitcoin reorganises.
- `tests/regtest/tx_finality_reorg.py`: statuses and fees on a proof-of-stake
  anchored chain, a block below the quorum, two anchor-driven reorganisations
  (one while electrs is killed, restarted on its index by
  `run-electrs-supervised.sh`).
- `src/rest.rs`:
  - Block JSON gains `bitcoin_anchor: {height, hash}` (parsed from the
    header; a Bitcoin testnet4 block on the public testnet).
  - Block JSON gains `pos_certificate`, decoded from the block's proof
    `solution`. Both certificate encodings are decoded (node `src/pos.h`):
    the bitfield form used by the current public-committee chain
    (`leader_sig`, `agg_sig(96)`, `signer_bitfield` - bit `i`, LSB-first
    within each byte, set means committee member `i` signed - with
    `signer_count` as its popcount), and the legacy embedded-member form
    (`leader_sig`, `agg_sig(96)`, then one 258-byte record per member:
    `secp_pubkey(33) + vrf_proof(81) + bls_pubkey(48) + bls_pop(96)`,
    exposed as `members` with `signer_count` = the member count).
    Solutions that are neither shape (genesis, escaping-stall blocks)
    yield no `pos_certificate` field.
  - Block JSON declares a `finalized` field, deliberately never set:
    `/block` is served purely from the index with no per-request daemon RPC
    (so it keeps working when the node blips); finality is served by
    `GET /sequentia/checkpoints` instead.
  - New routes `GET /sequentia/checkpoints` and `GET /sequentia/anchorstatus`
    (the RPC passthroughs above).
  - Unit tests (`sequentia_cert_tests`) for the certificate parser:
    synthetic 1/3/51/100-member certificates with every field offset
    asserted, a synthetic bitfield certificate, a real bitfield-certified
    block captured from the live public testnet
    (`tests/fixtures/sequentia-testnet-block-7454.bin`), plus rejection of
    leader-only and 64-byte-MuSig2 solutions.

- `src/elements/finality.rs`, `src/new_index/query.rs`, `src/bin/electrs.rs`:
  the main loop asks the node for its check of its tip's anchor against
  Bitcoin (`getanchorstatus`) each time it brings the index up to the node's
  tip, on a chain whose headers carry an anchor. A status's `bitcoin_anchor`
  gains `tip_anchor_status` when that check is of the anchor the depth is
  counted up to, and its `depth` is 0 while the node finds that anchor off
  Bitcoin's best chain. The node reports no Bitcoin height past its tip's
  anchor, so the depth is still counted up to that anchor.
- `src/util/fees.rs`: on Elements, the single-number fee (`get_tx_fee`, and
  so the mempool's fee totals and fee rates) falls back to the first asset a
  fee is paid in when none is paid in the native asset; `fees_by_asset`
  moved here from `src/elements/finality.rs`.
- `src/new_index/schema.rs`, `src/new_index/mempool.rs`,
  `src/new_index/query.rs`: `Query::lookup_txos` leaves out a previous output
  the index does not hold (a consensus-special spend, as the indexer already
  does) instead of stopping the process.
- `src/elements/contracts.rs`, `src/util/lru.rs`: the registry is read with
  connect and request timeouts; decoded transactions are kept in a cache
  bounded by count and size that drops the least recently used; the successor
  search is bounded per transaction (`MAX_TX_SUCCESSOR_TRIES`); an instance
  page reads spent outputs, not the transactions that made them, and settles
  whose a spend is before reading or decoding more.

Changes to upstream behaviour that are not Sequentia-specific (they apply to
every build):

- `src/new_index/mempool.rs`, `src/new_index/query.rs`: a transaction that
  replaces others (Replace-By-Fee) evicts them and their descendants from the
  mempool view when it is indexed, whether it arrives through a broadcast or
  a poll, so an outpoint never has two spenders there; removing a transaction
  takes only the spend edges that name it, and an inconsistency is logged
  instead of stopping the process. A mempool transaction whose previous
  output is not known is left unindexed (and fetched again at the next poll)
  instead of failing the whole mempool update. A broadcast transaction is
  fetched before the mempool's write lock is taken.
- `src/rest.rs`: requests are answered on the runtime's blocking pool, at most
  `MAX_CONCURRENT_REQUESTS` at once and `MAX_CONCURRENT_CONTRACT_REQUESTS` of
  them contract requests; one that waits `REQUEST_QUEUE_TIMEOUT` is answered
  503.
- `src/electrum/server.rs`: request lines are bounded
  (`MAX_ELECTRUM_LINE_BYTES`), connections have read and write timeouts and
  are capped in number (`MAX_ELECTRUM_CONNECTIONS`), and a failure to accept
  or to start a connection's threads closes that connection instead of
  stopping the process.

See the README's "REST API" section for the integrator-facing view of these
endpoints with live examples.

## Supporting tools in this repo (not part of the upstream trees)

- `anchor-decode-check/`: standalone validator that decodes a real captured
  Sequentia header (`getblockheader <hash> false` output) through the patched
  rust-elements and asserts the parsed anchor and the recomputed block hash
  match the node byte-for-byte. Run:
  `cd anchor-decode-check && cargo run --bin anchor-decode-check`.
  A second binary, `blockdiag`, decodes a full block plus each transaction
  individually to locate where a decoder loses byte alignment (this is how
  the issuance denomination delta was found).
- `run-electrs-supervised.sh` / `run-electrs-testnet4.sh` / `env.sh`: deploy
  and toolchain helpers, described in the README. The supervisor restarts
  electrs on its index after any exit; upstream's own reorg handling
  (`Indexer::update`, `Store::open`) undoes the rows of blocks that left the
  chain.

## How the port was validated

- `anchor-decode-check` passes against a real header: parsed anchor height
  and hash, and the recomputed block hash, match `sequentiad` exactly.
- `cargo test --features sequentia sequentia_cert` covers the certificate
  parser (including a shape that was also observed live on a real 51-member
  committee block on the pre-2026-07-05 chain).
- The Sequentia REST additions (`bitcoin_anchor`, `/sequentia/checkpoints`,
  `/sequentia/anchorstatus`, `/mempool/recent` fields, on-chain
  `/assets/registry`) were re-verified against the live public testnet API
  (https://sequentiatestnet.com/api) on 2026-07-08.
