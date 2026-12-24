use bitcoin::hashes::{sha256, Hash};
use elements::secp256k1_zkp::{PedersenCommitment, Tweak, ZERO_TWEAK};
use elements::{issuance::ContractHash, AssetId, TxIn};

pub mod asset;
#[cfg(feature = "sequentia")]
pub mod contracts;
#[cfg(feature = "sequentia")]
pub mod finality;
pub mod peg;
mod registry;

pub use asset::{lookup_asset, LiquidAsset};
pub use registry::{AssetRegistry, AssetSorting};

#[derive(Serialize, Deserialize, Clone)]
pub struct IssuanceValue {
    pub asset_id: AssetId,
    pub is_reissuance: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_blinding_nonce: Option<Tweak>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_hash: Option<ContractHash>,
    pub asset_entropy: sha256::Midstate,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assetamount: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assetamountcommitment: Option<PedersenCommitment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokenamount: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokenamountcommitment: Option<PedersenCommitment>,
}

impl IssuanceValue {
    /// SEQUENTIA: built from the input AND its transaction's outputs.
    ///
    /// A supervised issuance commits its freeze descriptor into the asset id,
    /// and that descriptor lives in a declaration output of this very
    /// transaction, so the id is only derivable with the outputs in hand.
    /// Without them this reported an asset that does not exist.
    pub fn from_txin(
        txin: &TxIn,
        outputs: &[elements::TxOut],
        supervision_in_force: bool,
    ) -> Self {
        let issuance = &txin.asset_issuance;
        let is_reissuance = issuance.asset_blinding_nonce != ZERO_TWEAK;

        let asset_entropy =
            crate::elements::asset::get_issuance_entropy_in_tx(txin, outputs, supervision_in_force)
                .expect("invalid issuance");
        let asset_id = AssetId::from_entropy(asset_entropy);

        let contract_hash = if !is_reissuance {
            Some(ContractHash::from_slice(&issuance.asset_entropy).expect("invalid asset entropy"))
        } else {
            None
        };

        IssuanceValue {
            asset_id,
            asset_entropy,
            contract_hash,
            is_reissuance,
            asset_blinding_nonce: if is_reissuance {
                Some(issuance.asset_blinding_nonce)
            } else {
                None
            },
            assetamount: issuance.amount.explicit(),
            assetamountcommitment: issuance.amount.commitment(),
            tokenamount: issuance.inflation_keys.explicit(),
            tokenamountcommitment: issuance.inflation_keys.commitment(),
        }
    }
}

// Traits to make rust-elements' types compatible with the changes made in rust-bitcoin v0.31
// Should hopefully eventually make its way into rust-elements itself.
pub mod ebcompact {
    pub trait SizeMethod {
        fn total_size(&self) -> usize;
    }
    impl SizeMethod for elements::Block {
        fn total_size(&self) -> usize {
            self.size()
        }
    }
    impl SizeMethod for elements::Transaction {
        fn total_size(&self) -> usize {
            self.size()
        }
    }

    pub trait ScriptMethods {
        fn is_p2wpkh(&self) -> bool;
        fn is_p2wsh(&self) -> bool;
        fn is_p2tr(&self) -> bool;
    }
    impl ScriptMethods for elements::Script {
        fn is_p2wpkh(&self) -> bool {
            self.is_v0_p2wpkh()
        }
        fn is_p2wsh(&self) -> bool {
            self.is_v0_p2wsh()
        }
        fn is_p2tr(&self) -> bool {
            self.is_v1_p2tr()
        }
    }

    pub trait TxidCompat {
        fn compute_txid(&self) -> elements::Txid;
    }
    impl TxidCompat for elements::Transaction {
        fn compute_txid(&self) -> elements::Txid {
            self.txid()
        }
    }
}
