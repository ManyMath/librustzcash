//! Checks of the inputs of a stored payment, before the payment is sent again.

use std::{collections::HashSet, hash::Hash};

use rusqlite::{Connection, Row, named_params};
use zcash_client_backend::data_api::wallet::TargetHeight;
use zcash_primitives::transaction::{Transaction, TxId};
use zcash_protocol::consensus;

use super::{common::tx_unexpired_condition, locking::is_locked_at};
use crate::{
    AccountUuid, IRONWOOD_TABLES_PREFIX, ORCHARD_TABLES_PREFIX, SAPLING_TABLES_PREFIX,
    error::SqliteClientError,
};

#[cfg(feature = "transparent-inputs")]
use {super::transparent::excluding_immature_coinbase_outputs, ::transparent::bundle::OutPoint};

/// Returns whether the wallet's view of the chain still permits every input of the payment.
///
/// See [`WalletDb::has_replayable_inputs`] for the contract.
///
/// [`WalletDb::has_replayable_inputs`]: crate::WalletDb::has_replayable_inputs
pub(crate) fn has_replayable_inputs<P: consensus::Parameters>(
    conn: &Connection,
    params: &P,
    account: AccountUuid,
    tx: &Transaction,
    target_height: TargetHeight,
) -> Result<bool, SqliteClientError> {
    let payment = Payment {
        conn,
        sibling_unexpired: tx_unexpired_condition(params, "sibling_tx"),
        txid: tx.txid(),
        account,
        target_height,
    };

    // Neither a transparent nor a Sapling bundle contains dummy inputs, so the recorded inputs
    // must account for all of them.
    let prevouts = tx
        .transparent_bundle()
        .into_iter()
        .flat_map(|bundle| bundle.prevouts().cloned())
        .collect::<HashSet<_>>();
    #[cfg(feature = "transparent-inputs")]
    let recorded_prevouts = payment.recorded_inputs(
        "transparent_received_output",
        "funding.txid, n.output_index",
        &excluding_immature_coinbase_outputs("funding"),
        |row| Ok(Some(OutPoint::new(row.get(0)?, row.get(1)?))),
    )?;
    #[cfg(not(feature = "transparent-inputs"))]
    let recorded_prevouts = Some(HashSet::new());
    if recorded_prevouts.as_ref() != Some(&prevouts) {
        return Ok(false);
    }

    let sapling_nullifiers = tx
        .sapling_bundle()
        .into_iter()
        .flat_map(|bundle| bundle.shielded_spends().iter().map(|s| s.nullifier().0))
        .collect::<HashSet<_>>();
    if payment.recorded_notes(SAPLING_TABLES_PREFIX)?.as_ref() != Some(&sapling_nullifiers) {
        return Ok(false);
    }

    let orchard_nullifiers = tx
        .orchard_bundle()
        .into_iter()
        .flat_map(|bundle| bundle.actions().iter().map(|a| a.nullifier().to_bytes()))
        .collect::<HashSet<_>>();
    let ironwood_nullifiers = tx
        .ironwood_bundle()
        .into_iter()
        .flat_map(|bundle| bundle.actions().iter().map(|a| a.nullifier().to_bytes()))
        .collect::<HashSet<_>>();
    let mut has_input = !prevouts.is_empty() || !sapling_nullifiers.is_empty();
    for (table_prefix, nullifiers) in [
        (ORCHARD_TABLES_PREFIX, orchard_nullifiers),
        (IRONWOOD_TABLES_PREFIX, ironwood_nullifiers),
    ] {
        let Some(recorded) = payment.recorded_notes(table_prefix)? else {
            return Ok(false);
        };
        if !recorded.is_subset(&nullifiers) {
            return Ok(false);
        }
        // A dummy spend looks like the spend of an unknown note. The spend of a known note is
        // not a dummy, so the wallet must have a record of it.
        let mut known = conn.prepare_cached(&format!(
            "SELECT EXISTS (SELECT 1 FROM {table_prefix}_received_notes WHERE nf = :nf)"
        ))?;
        for nf in nullifiers.difference(&recorded) {
            if known.query_row(named_params![":nf": nf], |row| row.get::<_, bool>(0))? {
                return Ok(false);
            }
        }
        has_input |= !recorded.is_empty();
    }
    Ok(has_input)
}

/// The payment whose recorded inputs are checked.
struct Payment<'a> {
    conn: &'a Connection,
    /// The SQL condition that the transaction `sibling_tx` is unexpired.
    sibling_unexpired: String,
    txid: TxId,
    account: AccountUuid,
    target_height: TargetHeight,
}

impl Payment<'_> {
    /// Returns the nullifiers of the notes of one pool that the wallet recorded as inputs of the
    /// payment. Returns `None` if one of the notes cannot be spent by the payment now.
    fn recorded_notes(
        &self,
        table_prefix: &str,
    ) -> Result<Option<HashSet<[u8; 32]>>, SqliteClientError> {
        self.recorded_inputs(
            &format!("{table_prefix}_received_note"),
            "n.nf, NULL",
            "1",
            |row| row.get(0),
        )
    }

    /// Returns the identities of the outputs that the wallet recorded as inputs of the payment.
    /// Returns `None` if one of them cannot be spent by the payment now.
    ///
    /// - `kind`: the name stem of the tables that hold the outputs and their spends.
    /// - `identity_columns`: two SQL expressions, from which `identity` reads the identity of an
    ///   output. It reads `None` if the identity is unknown.
    /// - `spendable`: a further SQL condition on the output.
    fn recorded_inputs<I: Eq + Hash>(
        &self,
        kind: &str,
        identity_columns: &str,
        spendable: &str,
        identity: impl Fn(&Row<'_>) -> Result<Option<I>, rusqlite::Error>,
    ) -> Result<Option<HashSet<I>>, SqliteClientError> {
        let sibling_unexpired = &self.sibling_unexpired;
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {identity_columns}, n.lock_expiry_height,
                 a.uuid = :account
                 AND payment.mined_height IS NULL
                 AND IFNULL(funding.mined_height < :target_height, 0)
                 AND ({spendable})
                 AND NOT EXISTS (
                     SELECT 1 FROM {kind}_spends sibling
                     JOIN transactions sibling_tx ON sibling_tx.id_tx = sibling.transaction_id
                     WHERE sibling.{kind}_id = n.id
                     AND sibling_tx.id_tx <> payment.id_tx
                     AND ({sibling_unexpired})
                 )
             FROM transactions payment
             JOIN {kind}_spends s ON s.transaction_id = payment.id_tx
             JOIN {kind}s n ON n.id = s.{kind}_id
             JOIN accounts a ON a.id = n.account_id
             JOIN transactions funding ON funding.id_tx = n.transaction_id
             WHERE payment.txid = :txid"
        ))?;
        let mut rows = stmt.query(named_params![
            ":txid": self.txid.as_ref(),
            ":account": self.account.0,
            ":target_height": u32::from(self.target_height),
        ])?;
        let mut inputs = HashSet::new();
        while let Some(row) = rows.next()? {
            let locked = is_locked_at(row.get(2)?, self.target_height);
            let permitted = row.get::<_, bool>(3)?;
            let Some(input) = identity(row)?.filter(|_| permitted && !locked) else {
                return Ok(None);
            };
            inputs.insert(input);
        }
        Ok(Some(inputs))
    }
}

#[cfg(test)]
mod tests;
