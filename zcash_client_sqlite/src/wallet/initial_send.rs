//! Revocation of a payment that the wallet stored, but that was never sent.

use rusqlite::{OptionalExtension, named_params};
use zcash_client_backend::wallet::LockOwner;
use zcash_primitives::transaction::TxId;
use zcash_protocol::consensus;

use super::{common::tx_unexpired_condition, mempool_height};
use crate::{
    AccountUuid,
    error::{AbandonRefusal, SqliteClientError},
};

/// The name stem of the tables that hold the received outputs of each pool, and the spends of
/// those outputs. The tables exist whether or not the feature flag of the pool is enabled.
const RECEIVED_OUTPUT_KINDS: [&str; 4] = [
    "sapling_received_note",
    "orchard_received_note",
    "ironwood_received_note",
    "transparent_received_output",
];

/// Returns whether the wallet holds any evidence that the transaction existed before: its data, a
/// request to retrieve that data, or a spend of one of its transparent outputs.
pub(crate) fn is_transaction_known(
    conn: &rusqlite::Connection,
    txid: TxId,
) -> Result<bool, SqliteClientError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM transactions WHERE txid = :txid)
             OR EXISTS (SELECT 1 FROM tx_retrieval_queue WHERE txid = :txid)
             OR EXISTS (SELECT 1 FROM transparent_spend_map WHERE prevout_txid = :txid)",
        named_params![":txid": txid.as_ref()],
        |row| row.get(0),
    )?)
}

/// Deletes the stored payment `txid`, and makes its inputs spendable again.
///
/// The writes are atomic only if the caller rolls back `conn` when this returns an error.
///
/// See [`WalletDb::abandon_initial_send`] for the contract.
///
/// [`WalletDb::abandon_initial_send`]: crate::WalletDb::abandon_initial_send
pub(crate) fn abandon<P: consensus::Parameters>(
    conn: &rusqlite::Transaction<'_>,
    params: &P,
    txid: TxId,
    account: AccountUuid,
    raw: &[u8],
    reservation: Option<LockOwner>,
) -> Result<(), SqliteClientError> {
    let refuse = |refusal| Err(SqliteClientError::AbandonRefused(txid, refusal));

    let (exclusive, foreign_keys) = conn.query_row(
        "SELECT (SELECT locking_mode FROM pragma_locking_mode) = 'exclusive',
                (SELECT foreign_keys FROM pragma_foreign_keys)",
        [],
        |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
    )?;
    if !exclusive {
        return refuse(AbandonRefusal::ConnectionNotExclusive);
    }
    // The deletion of the transaction relies on the cascade to its dependent rows.
    if !foreign_keys {
        return refuse(AbandonRefusal::ForeignKeysNotEnforced);
    }

    let pending = conn
        .query_row(
            "SELECT id_tx, expiry_height FROM transactions
             WHERE txid = :txid AND raw = :raw AND created IS NOT NULL
             AND mined_height IS NULL AND block IS NULL AND tx_index IS NULL
             AND confirmed_unmined_at_height IS NULL",
            named_params![":txid": txid.as_ref(), ":raw": raw],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, u32>(1)?)),
        )
        .optional()?;
    let Some((payment, expiry_height)) = pending else {
        return refuse(AbandonRefusal::NotPending);
    };

    // The cascade must not delete the record of a spend by another transaction. That covers an
    // output of the payment that another transaction spends.
    let mapped_descendant = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM transparent_spend_map WHERE prevout_txid = :txid)",
        named_params![":txid": txid.as_ref()],
        |row| row.get::<_, bool>(0),
    )?;
    if mapped_descendant {
        return refuse(AbandonRefusal::InputsNotReleasable);
    }

    // An expired sibling stays in the history, but it no longer encumbers the input. This is the
    // rule by which input selection decides whether an output is spent.
    let target_height = mempool_height(conn)?.ok_or(SqliteClientError::ChainHeightUnknown)?;
    let sibling_unexpired = tx_unexpired_condition(params, "sibling_tx");
    let mut input_count = 0;
    for kind in RECEIVED_OUTPUT_KINDS {
        let (count, blocked) = conn.query_row(
            &format!(
                "SELECT COUNT(*), COALESCE(SUM(
                     s.transaction_id <> :payment
                     OR n.transaction_id = :payment
                     OR n.lock_owner IS NOT NULL
                     OR a.uuid <> :account
                     OR EXISTS (
                         SELECT 1 FROM {kind}_spends sibling
                         JOIN transactions sibling_tx ON sibling_tx.id_tx = sibling.transaction_id
                         WHERE sibling.{kind}_id = n.id
                         AND sibling_tx.id_tx <> :payment
                         AND ({sibling_unexpired})
                     )
                 ), 0)
                 FROM {kind}_spends s
                 JOIN {kind}s n ON n.id = s.{kind}_id
                 JOIN accounts a ON a.id = n.account_id
                 WHERE s.transaction_id = :payment OR n.transaction_id = :payment"
            ),
            named_params![
                ":payment": payment,
                ":account": account.0,
                ":target_height": u32::from(target_height),
            ],
            |row| Ok((row.get::<_, usize>(0)?, row.get::<_, usize>(1)?)),
        )?;
        if blocked > 0 {
            return refuse(AbandonRefusal::InputsNotReleasable);
        }
        input_count += count;
        if let Some(owner) = reservation {
            conn.execute(
                &format!(
                    "UPDATE {kind}s
                     SET lock_expiry_height = :expiry_height, lock_owner = :owner
                     WHERE id IN (
                         SELECT {kind}_id FROM {kind}_spends WHERE transaction_id = :payment
                     )"
                ),
                named_params![
                    ":expiry_height": expiry_height,
                    ":owner": owner.as_bytes(),
                    ":payment": payment,
                ],
            )?;
        }
    }
    if input_count == 0 {
        return refuse(AbandonRefusal::NoWalletInputs);
    }

    // Storing the payment ended the search for other spends of its transparent inputs. Resume it,
    // or a spend that is made elsewhere would go unnoticed.
    conn.execute(
        "INSERT INTO transparent_spend_search_queue (address, transaction_id, output_index)
         SELECT n.address, n.transaction_id, n.output_index
         FROM transparent_received_output_spends s
         JOIN transparent_received_outputs n ON n.id = s.transparent_received_output_id
         WHERE s.transaction_id = :payment
         ON CONFLICT (transaction_id, output_index) DO NOTHING",
        named_params![":payment": payment],
    )?;
    // Storing the payment also attached the requests for the transactions that funded it to the
    // payment. Detach them, because the cascade would delete a request that existed before.
    conn.execute(
        "UPDATE tx_retrieval_queue SET dependent_transaction_id = NULL
         WHERE dependent_transaction_id = :payment",
        named_params![":payment": payment],
    )?;
    conn.execute(
        "DELETE FROM tx_retrieval_queue WHERE txid = :txid",
        named_params![":txid": txid.as_ref()],
    )?;
    conn.execute(
        "DELETE FROM transactions WHERE id_tx = :payment",
        named_params![":payment": payment],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests;
