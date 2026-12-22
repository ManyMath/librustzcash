//! A wallet that pays from one shielded pool, for the tests of what the wallet does with a payment
//! after storing it.

use zcash_client_backend::data_api::{
    Account as _,
    testing::{
        AddressType, TestBuilder, TestState, pool::ShieldedPoolTester, sapling::SaplingPoolTester,
    },
};
use zcash_primitives::{block::BlockHash, transaction::TxId};
use zcash_protocol::{
    ShieldedPool, consensus::BlockHeight, local_consensus::LocalNetwork, value::Zatoshis,
};

use rusqlite::Connection;

use super::{
    BlockCache,
    db::{TestDb, TestDbFactory},
};

#[cfg(feature = "orchard")]
use zcash_client_backend::data_api::testing::{IronwoodFvk, orchard::OrchardPoolTester};
#[cfg(feature = "orchard")]
use zcash_protocol::consensus::NetworkUpgrade;
#[cfg(feature = "transparent-inputs")]
use {
    ::transparent::bundle::{OutPoint, TxOut},
    zcash_client_backend::{
        data_api::{
            WalletRead, WalletWrite,
            testing::single_output_change_strategy,
            wallet::{ConfirmationsPolicy, SpendingKeys, input_selection::GreedyInputSelector},
        },
        fees::StandardFeeRule,
        wallet::WalletTransparentOutput,
    },
    zcash_keys::{
        address::TransparentReceiver,
        keys::{UnifiedAddressRequest, transparent::TransparentKeyScope},
    },
};

/// The state of a test wallet with a block cache.
pub(crate) type State = TestState<BlockCache, TestDb, LocalNetwork>;

/// The value of a received note. One note funds one payment of [`PAYMENT_VALUE`] with change.
pub(crate) const NOTE_VALUE: Zatoshis = Zatoshis::const_from_u64(100_000);

/// The value of a payment.
pub(crate) const PAYMENT_VALUE: Zatoshis = Zatoshis::const_from_u64(30_000);

/// The transaction ID of a transaction that competes with, or depends on, a payment.
pub(crate) const OTHER_TXID: [u8; 32] = [0xaa; 32];

/// The seed of the recipient of a payment, which is not an account of the wallet.
const RECIPIENT_SEED: [u8; 32] = [0xf5; 32];

/// The shielded pools that the enabled features support.
pub(crate) const POOLS: &[ShieldedPool] = &[
    ShieldedPool::Sapling,
    #[cfg(feature = "orchard")]
    ShieldedPool::Orchard,
    #[cfg(feature = "orchard")]
    ShieldedPool::Ironwood,
];

/// The default test network with every network upgrade through NU6.3, which activates the Ironwood
/// pool, active from the Sapling activation height.
#[cfg(feature = "orchard")]
fn ironwood_active_network() -> LocalNetwork {
    TestBuilder::<(), ()>::DEFAULT_NETWORK
        .activating_through(NetworkUpgrade::Nu6_3, BlockHeight::from_u32(100_000))
        .expect("the activation heights are in activation order")
}

/// Builds a wallet with one account and no notes, on a network in which a payment can spend notes
/// of `pool`.
pub(crate) fn empty_wallet(pool: ShieldedPool) -> State {
    let network = match pool {
        ShieldedPool::Sapling | ShieldedPool::Orchard => TestBuilder::<(), ()>::DEFAULT_NETWORK,
        #[cfg(feature = "orchard")]
        ShieldedPool::Ironwood => ironwood_active_network(),
        #[cfg(not(feature = "orchard"))]
        ShieldedPool::Ironwood => panic!("requires the orchard feature"),
    };
    TestBuilder::new()
        .with_network(network)
        .with_data_store_factory(TestDbFactory::default())
        .with_block_cache(BlockCache::new())
        .with_account_from_sapling_activation(BlockHash([0; 32]))
        .build()
}

/// Adds a block in which the account receives a note in `pool`, without scanning it. Returns its
/// height and the nullifier of the note.
pub(crate) fn generate_note(
    st: &mut State,
    pool: ShieldedPool,
    value: Zatoshis,
) -> (BlockHeight, [u8; 32]) {
    match pool {
        ShieldedPool::Sapling => {
            let fvk = SaplingPoolTester::test_account_fvk(st);
            let (height, _, nf) = st.generate_next_block(&fvk, AddressType::DefaultExternal, value);
            (height, nf.0)
        }
        #[cfg(feature = "orchard")]
        ShieldedPool::Orchard => {
            let fvk = OrchardPoolTester::test_account_fvk(st);
            let (height, _, nf) = st.generate_next_block(&fvk, AddressType::DefaultExternal, value);
            (height, nf.to_bytes())
        }
        #[cfg(feature = "orchard")]
        ShieldedPool::Ironwood => {
            let fvk = IronwoodFvk(OrchardPoolTester::test_account_fvk(st));
            let (height, _, nf) = st.generate_next_block(&fvk, AddressType::DefaultExternal, value);
            (height, nf.to_bytes())
        }
        #[cfg(not(feature = "orchard"))]
        ShieldedPool::Orchard | ShieldedPool::Ironwood => panic!("requires the orchard feature"),
    }
}

/// Receives a note as [`generate_note`] does, and scans its block.
pub(crate) fn receive_note(
    st: &mut State,
    pool: ShieldedPool,
    value: Zatoshis,
) -> (BlockHeight, [u8; 32]) {
    let (height, nf) = generate_note(st, pool, value);
    st.scan_cached_blocks(height, 1);
    (height, nf)
}

/// Creates and stores a payment of `value` to a recipient outside the wallet.
pub(crate) fn pay(st: &mut State, pool: ShieldedPool, value: Zatoshis) -> TxId {
    let to = match pool {
        ShieldedPool::Sapling => {
            SaplingPoolTester::sk_default_address(&SaplingPoolTester::sk(&RECIPIENT_SEED))
        }
        #[cfg(feature = "orchard")]
        ShieldedPool::Orchard | ShieldedPool::Ironwood => {
            OrchardPoolTester::sk_default_address(&OrchardPoolTester::sk(&RECIPIENT_SEED))
        }
        #[cfg(not(feature = "orchard"))]
        ShieldedPool::Orchard | ShieldedPool::Ironwood => panic!("requires the orchard feature"),
    };
    let account = st.test_account().unwrap().clone();
    let to = to.to_zcash_address(st.network());
    let txids = st.create_standard_transaction(&account, to, value).unwrap();
    assert_eq!(txids.len(), 1);
    *txids.first()
}

/// Returns the identifier of the only account.
pub(crate) fn account_id(st: &State) -> crate::AccountUuid {
    st.test_account().unwrap().id()
}

/// Returns the name stem of the tables of `pool`.
pub(crate) fn table_stem(pool: ShieldedPool) -> &'static str {
    match pool {
        ShieldedPool::Sapling => "sapling_received_note",
        ShieldedPool::Orchard => "orchard_received_note",
        ShieldedPool::Ironwood => "ironwood_received_note",
    }
}

/// Records the transaction [`OTHER_TXID`] as a spend of the one note that `condition` selects.
pub(crate) fn insert_spend(
    conn: &Connection,
    pool: ShieldedPool,
    condition: &str,
    expiry_height: BlockHeight,
) {
    let other = conn
        .query_row(
            "INSERT INTO transactions (txid, expiry_height, min_observed_height)
             VALUES (?1, ?2, 0) RETURNING id_tx",
            (OTHER_TXID, u32::from(expiry_height)),
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    let kind = table_stem(pool);
    let inserted = conn
        .execute(
            &format!(
                "INSERT INTO {kind}_spends ({kind}_id, transaction_id)
                 SELECT n.id, ?1 FROM {kind}s n WHERE {condition}"
            ),
            [other],
        )
        .unwrap();
    assert_eq!(inserted, 1);
}

/// Selects the note that the payment spends.
pub(crate) fn input_condition(pool: ShieldedPool) -> String {
    let kind = table_stem(pool);
    format!("n.id IN (SELECT {kind}_id FROM {kind}_spends)")
}

/// The receiver of the transparent output in [`wallet_with_utxo`].
#[cfg(feature = "transparent-inputs")]
fn transparent_receiver(st: &State) -> ::transparent::address::TransparentAddress {
    let address = st
        .wallet()
        .get_last_generated_address_matching(
            account_id(st),
            UnifiedAddressRequest::AllAvailableKeys,
        )
        .unwrap()
        .unwrap();
    *address
        .transparent()
        .and_then(TransparentReceiver::legacy)
        .unwrap()
}

/// Builds a wallet that has received one transparent output of [`NOTE_VALUE`], in the block at the
/// chain tip.
#[cfg(feature = "transparent-inputs")]
pub(crate) fn wallet_with_utxo() -> State {
    let mut st = empty_wallet(ShieldedPool::Sapling);
    // The wallet needs a block below that of the output, to which a test can truncate it.
    st.generate_and_scan_empty_blocks(1);
    let (height, _) = st.generate_empty_block();
    st.scan_cached_blocks(height, 1);
    let utxo = WalletTransparentOutput::from_parts(
        OutPoint::fake(),
        TxOut::new(NOTE_VALUE, transparent_receiver(&st).script().into()),
        Some(height),
        Some(account_id(&st)),
        Some(TransparentKeyScope::EXTERNAL),
        None,
    )
    .unwrap();
    st.wallet_mut()
        .put_received_transparent_utxo(&utxo)
        .unwrap();
    st
}

/// Creates and stores a payment that shields the output of [`wallet_with_utxo`].
#[cfg(feature = "transparent-inputs")]
pub(crate) fn shield(st: &mut State) -> TxId {
    let account = st.test_account().unwrap().clone();
    let receiver = TransparentReceiver::from(transparent_receiver(st));
    let change_strategy =
        single_output_change_strategy(StandardFeeRule::Zip317, None, ShieldedPool::Sapling);
    let spending_keys = SpendingKeys::from_unified_spending_key(account.usk().clone());
    let txids = st
        .shield_transparent_funds(
            &GreedyInputSelector::new(),
            &change_strategy,
            Zatoshis::ZERO,
            &spending_keys,
            &[receiver],
            account.id(),
            ConfirmationsPolicy::MIN,
        )
        .unwrap();
    assert_eq!(txids.len(), 1);
    *txids.first()
}
