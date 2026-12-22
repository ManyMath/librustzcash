use uuid::Uuid;
use zcash_client_backend::data_api::{WalletRead, wallet::TargetHeight};
use zcash_primitives::transaction::{Transaction, TxId};
use zcash_protocol::{ShieldedPool, consensus::BlockHeight, value::Zatoshis};

use crate::{
    AccountUuid,
    testing::sent_payment::{
        NOTE_VALUE, PAYMENT_VALUE, POOLS, State, account_id, empty_wallet, input_condition,
        insert_spend, pay, receive_note, table_stem,
    },
    wallet::mempool_height,
};

#[cfg(feature = "transparent-inputs")]
use crate::testing::sent_payment::{shield, wallet_with_utxo};

/// A payment value that one note cannot fund, and that two notes can.
const TWO_NOTE_PAYMENT: Zatoshis = Zatoshis::const_from_u64(150_000);

/// A payment value that the change of a payment of [`PAYMENT_VALUE`] can fund.
const SECOND_PAYMENT: Zatoshis = Zatoshis::const_from_u64(10_000);

fn target_height(st: &State) -> TargetHeight {
    mempool_height(st.wallet().conn()).unwrap().unwrap()
}

fn stored(st: &State, txid: TxId) -> Transaction {
    st.wallet().get_transaction(txid).unwrap().unwrap()
}

fn replayable_at(st: &State, tx: &Transaction, target_height: TargetHeight) -> bool {
    st.wallet()
        .db()
        .has_replayable_inputs(account_id(st), tx, target_height)
        .unwrap()
}

fn replayable(st: &State, tx: &Transaction) -> bool {
    replayable_at(st, tx, target_height(st))
}

/// Returns a wallet that stored a payment from its only note, with the height of the note.
fn wallet_with_payment(pool: ShieldedPool) -> (State, Transaction, BlockHeight) {
    let mut st = empty_wallet(pool);
    st.generate_and_scan_empty_blocks(1);
    let (note_height, _) = receive_note(&mut st, pool, NOTE_VALUE);
    let txid = pay(&mut st, pool, PAYMENT_VALUE);
    let tx = stored(&st, txid);
    (st, tx, note_height)
}

#[test]
fn a_stored_payment_is_replayable_until_it_is_mined() {
    for pool in POOLS {
        let (mut st, tx, note_height) = wallet_with_payment(*pool);
        assert!(replayable(&st, &tx), "{pool:?}");
        // The note is not spendable at its own height.
        assert!(!replayable_at(&st, &tx, TargetHeight::from(note_height)));

        st.generate_and_scan_empty_blocks(1);
        assert!(replayable(&st, &tx), "{pool:?}");

        let (height, _) = st.generate_next_block_from_tx(1, &tx);
        st.scan_cached_blocks(height, 1);
        assert!(!replayable(&st, &tx), "{pool:?}");
    }
}

#[test]
fn inputs_of_an_unknown_payment_or_account_are_not_replayable() {
    for pool in POOLS {
        let (st, tx, _) = wallet_with_payment(*pool);
        let other_account = AccountUuid::from_uuid(Uuid::from_u128(1));
        let target_height = target_height(&st);
        assert!(
            !st.wallet()
                .db()
                .has_replayable_inputs(other_account, &tx, target_height)
                .unwrap()
        );

        st.wallet()
            .conn()
            .execute(
                "DELETE FROM transactions WHERE txid = ?1",
                [tx.txid().as_ref()],
            )
            .unwrap();
        assert!(!replayable(&st, &tx), "{pool:?}");
    }
}

#[test]
fn an_input_is_not_replayable_while_its_funding_is_unmined() {
    for pool in POOLS {
        let (mut st, tx, note_height) = wallet_with_payment(*pool);
        st.truncate_to_height_retaining_cache(note_height - 1);
        assert!(!replayable(&st, &tx), "{pool:?}");
        // The next chain contains the same block.
        st.scan_cached_blocks(note_height, 1);
        assert!(replayable(&st, &tx), "{pool:?}");
    }
}

/// The nullifier of a Sapling note depends on its position in the note commitment tree, and that of
/// an Orchard or Ironwood note does not.
///
/// The Orchard and Ironwood payments pass although the reorganization removed their anchors: the
/// check covers the inputs only.
#[test]
fn a_moved_note_is_replayable_only_if_it_keeps_its_nullifier() {
    for pool in POOLS {
        let (mut st, funding, _) = wallet_with_payment(*pool);
        let (funding_height, _) = st.generate_next_block_from_tx(1, &funding);
        st.scan_cached_blocks(funding_height, 1);
        // This payment spends the change of the first one.
        let txid = pay(&mut st, *pool, SECOND_PAYMENT);
        let tx = stored(&st, txid);
        assert!(replayable(&st, &tx), "{pool:?}");

        // The new chain has another note before the funding transaction.
        st.truncate_to_height(funding_height - 1);
        receive_note(&mut st, *pool, NOTE_VALUE);
        let (new_height, _) = st.generate_next_block_from_tx(1, &funding);
        st.scan_cached_blocks(new_height, 1);
        assert_eq!(
            st.wallet().get_tx_height(funding.txid()).unwrap(),
            Some(new_height)
        );

        let exp_replayable = match pool {
            ShieldedPool::Sapling => false,
            ShieldedPool::Orchard | ShieldedPool::Ironwood => true,
        };
        assert_eq!(replayable(&st, &tx), exp_replayable, "{pool:?}");
    }
}

#[test]
fn an_input_with_another_unexpired_spend_is_not_replayable() {
    for pool in POOLS {
        let target = |st: &State| BlockHeight::from(target_height(st));
        let (st, tx, _) = wallet_with_payment(*pool);
        insert_spend(
            st.wallet().conn(),
            *pool,
            &input_condition(*pool),
            target(&st),
        );
        assert!(!replayable(&st, &tx), "{pool:?}");

        let (st, tx, _) = wallet_with_payment(*pool);
        let expired = target(&st) - 1;
        insert_spend(st.wallet().conn(), *pool, &input_condition(*pool), expired);
        assert!(replayable(&st, &tx), "{pool:?}");
    }
}

#[test]
fn a_locked_input_is_not_replayable() {
    for pool in POOLS {
        let (st, tx, _) = wallet_with_payment(*pool);
        let target_height = BlockHeight::from(target_height(&st));
        for (lock_expiry_height, exp_replayable) in
            [(target_height, false), (target_height - 1, true)]
        {
            let kind = table_stem(*pool);
            st.wallet()
                .conn()
                .execute(
                    &format!("UPDATE {kind}s SET lock_expiry_height = ?1"),
                    [u32::from(lock_expiry_height)],
                )
                .unwrap();
            assert_eq!(replayable(&st, &tx), exp_replayable, "{pool:?}");
        }
    }
}

/// An input without a spend record must not pass for a dummy spend because another input has one.
#[test]
fn every_known_input_must_be_recorded() {
    for pool in POOLS {
        let mut st = empty_wallet(*pool);
        receive_note(&mut st, *pool, NOTE_VALUE);
        receive_note(&mut st, *pool, NOTE_VALUE);
        let txid = pay(&mut st, *pool, TWO_NOTE_PAYMENT);
        let tx = stored(&st, txid);
        assert!(replayable(&st, &tx), "{pool:?}");

        let kind = table_stem(*pool);
        let deleted = st
            .wallet()
            .conn()
            .execute(
                &format!(
                    "DELETE FROM {kind}_spends
                     WHERE {kind}_id = (SELECT MIN({kind}_id) FROM {kind}_spends)"
                ),
                [],
            )
            .unwrap();
        assert_eq!(deleted, 1);
        assert!(!replayable(&st, &tx), "{pool:?}");
    }
}

/// Sapling bundles have no dummy spends, so a Sapling spend that the wallet does not know is an
/// input that it cannot check.
#[test]
fn an_unknown_sapling_spend_is_not_a_dummy() {
    let mut st = empty_wallet(ShieldedPool::Sapling);
    receive_note(&mut st, ShieldedPool::Sapling, NOTE_VALUE);
    receive_note(&mut st, ShieldedPool::Sapling, NOTE_VALUE);
    let txid = pay(&mut st, ShieldedPool::Sapling, TWO_NOTE_PAYMENT);
    let tx = stored(&st, txid);
    st.wallet()
        .conn()
        .execute(
            "DELETE FROM sapling_received_notes
             WHERE id = (SELECT MIN(sapling_received_note_id) FROM sapling_received_note_spends)",
            [],
        )
        .unwrap();
    assert!(!replayable(&st, &tx));
}

#[cfg(feature = "transparent-inputs")]
#[test]
fn a_transparent_input_is_replayable_while_its_funding_is_mined_and_mature() {
    /// The position of the coinbase transaction in a block.
    const COINBASE_INDEX: u32 = 0;

    let mut st = wallet_with_utxo();
    let txid = shield(&mut st);
    let tx = stored(&st, txid);
    assert!(replayable(&st, &tx));

    st.wallet()
        .conn()
        .execute(
            "UPDATE transactions SET tx_index = ?1 WHERE txid <> ?2",
            rusqlite::params![COINBASE_INDEX, txid.as_ref()],
        )
        .unwrap();
    assert!(!replayable(&st, &tx));

    let tip = st.wallet().chain_height().unwrap().unwrap();
    st.truncate_to_height(tip - 1);
    assert!(!replayable(&st, &tx));
}

#[cfg(feature = "transparent-inputs")]
#[test]
fn a_transparent_input_without_a_spend_record_is_not_replayable() {
    let mut st = wallet_with_utxo();
    let txid = shield(&mut st);
    let tx = stored(&st, txid);
    st.wallet()
        .conn()
        .execute("DELETE FROM transparent_received_output_spends", [])
        .unwrap();
    assert!(!replayable(&st, &tx));
}
