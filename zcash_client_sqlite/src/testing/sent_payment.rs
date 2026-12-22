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

use super::{
    BlockCache,
    db::{TestDb, TestDbFactory},
};

#[cfg(feature = "orchard")]
use zcash_client_backend::data_api::testing::{
    IronwoodFvk, ironwood_active_network, orchard::OrchardPoolTester,
};
/// The state of a test wallet with a block cache.
pub(crate) type State = TestState<BlockCache, TestDb, LocalNetwork>;

/// The value of a received note. One note funds one payment of [`PAYMENT_VALUE`] with change.
pub(crate) const NOTE_VALUE: Zatoshis = Zatoshis::const_from_u64(100_000);

/// The value of a payment.
pub(crate) const PAYMENT_VALUE: Zatoshis = Zatoshis::const_from_u64(30_000);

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
