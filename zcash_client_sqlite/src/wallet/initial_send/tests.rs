use std::path::Path;

use assert_matches::assert_matches;
use rand_chacha::ChaChaRng;
use rusqlite::{Connection, MAIN_DB, types::Value};
use tempfile::NamedTempFile;
use zcash_client_backend::{
    data_api::{
        OutputLockStore, SentTransaction, TransactionStatus, WalletRead, WalletWrite,
        wallet::{TargetHeight, decrypt_and_store_transaction},
    },
    util::testing::FixedClock,
    wallet::LockOwner,
};
use zcash_primitives::transaction::Transaction;
use zcash_protocol::{
    ShieldedPool, TxId, consensus::BlockHeight, local_consensus::LocalNetwork, value::BalanceError,
};

use crate::{
    AccountUuid, InitialSend, WalletDb,
    error::{AbandonRefusal, SqliteClientError},
    testing::{
        db::{test_clock, test_rng},
        sent_payment::{
            NOTE_VALUE, OTHER_TXID, PAYMENT_VALUE, POOLS, State, account_id, empty_wallet,
            input_condition, insert_spend, pay, receive_note, table_stem,
        },
    },
    wallet::mempool_height,
};

#[cfg(feature = "transparent-inputs")]
use crate::testing::sent_payment::{shield, wallet_with_utxo};

type Db = WalletDb<Connection, LocalNetwork, FixedClock, ChaChaRng>;

/// The owner of the reservations that the tests restore.
const OWNER: LockOwner = LockOwner::new([7; 32]);

/// A payment, and the wallet database as it was before the wallet stored the payment.
struct Unsent {
    st: State,
    image: Vec<u8>,
    tx: Transaction,
    target_height: TargetHeight,
}

/// A payment that a connection stored, with the evidence that is needed to revoke it.
struct Stored {
    send: InitialSend,
    raw: Vec<u8>,
    changes: u64,
}

impl Unsent {
    /// Creates a payment with `create`, and keeps the state of the database before it.
    fn new(mut st: State, create: impl FnOnce(&mut State) -> TxId) -> Self {
        let image = st.wallet().conn().serialize(MAIN_DB).unwrap().to_vec();
        let target_height = mempool_height(st.wallet().conn()).unwrap().unwrap();
        let txid = create(&mut st);
        let tx = st.wallet().get_transaction(txid).unwrap().unwrap();
        Unsent {
            st,
            image,
            tx,
            target_height,
        }
    }

    /// Creates a payment that spends the only note of a wallet.
    fn from_note(pool: ShieldedPool) -> Self {
        let mut st = empty_wallet(pool);
        receive_note(&mut st, pool, NOTE_VALUE);
        Self::new(st, |st| pay(st, pool, PAYMENT_VALUE))
    }

    /// Writes the database, as it was before the payment, to a file.
    fn write_file(&self) -> NamedTempFile {
        let file = NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &self.image).unwrap();
        file
    }

    /// Stores the payment and its change in one database transaction, as a wallet does before it
    /// sends a payment.
    fn store(&self, db: &mut Db) -> Stored {
        let network = *self.st.network();
        let account = account_id(&self.st);
        let fee = self
            .tx
            .fee_paid(|_| Ok::<_, BalanceError>(Some(NOTE_VALUE)))
            .unwrap()
            .unwrap();
        #[cfg(feature = "transparent-inputs")]
        let utxos_spent = self
            .tx
            .transparent_bundle()
            .into_iter()
            .flat_map(|bundle| bundle.prevouts().cloned())
            .collect::<Vec<_>>();
        let sent = SentTransaction::new(
            &self.tx,
            std::time::SystemTime::UNIX_EPOCH.into(),
            self.target_height,
            account,
            &[],
            fee,
            #[cfg(feature = "transparent-inputs")]
            &utxos_spent,
        );
        let send = db
            .transactionally_with_extension::<_, _, SqliteClientError>(|wdb, ext| {
                let send = ext.initial_send(self.tx.txid())?;
                wdb.store_transactions_to_be_sent(std::slice::from_ref(&sent))?;
                decrypt_and_store_transaction(&network, wdb, &self.tx, None)?;
                Ok(send)
            })
            .unwrap();
        let changes = db.conn.total_changes();
        let mut raw = vec![];
        self.tx.write(&mut raw).unwrap();
        Stored { send, raw, changes }
    }

    fn abandon(
        &self,
        db: &mut Db,
        stored: Stored,
        reservation: Option<LockOwner>,
    ) -> Result<(), SqliteClientError> {
        let account = account_id(&self.st);
        db.transactionally(|wdb| {
            wdb.abandon_initial_send(
                stored.send,
                account,
                &stored.raw,
                stored.changes,
                reservation,
            )
        })
    }

    /// Applies `change` to a wallet that stored the payment, and then returns the refusal of an
    /// abandonment that knows of the change.
    fn refusal_after(&self, change: impl FnOnce(&mut Db)) -> AbandonRefusal {
        let file = self.write_file();
        let mut db = open_exclusive(file.path(), *self.st.network());
        let mut stored = self.store(&mut db);
        change(&mut db);
        stored.changes = db.conn.total_changes();
        let exp_contents = contents(&db.conn);
        let refusal = refused(self.abandon(&mut db, stored, Some(OWNER)));
        assert_eq!(contents(&db.conn), exp_contents);
        refusal
    }
}

fn open(path: &Path, network: LocalNetwork) -> Db {
    WalletDb::for_path(path, network, test_clock(), test_rng()).unwrap()
}

/// Opens the database, and takes the exclusive lock that the connection then keeps.
fn open_exclusive(path: &Path, network: LocalNetwork) -> Db {
    let db = open(path, network);
    hold_exclusive_lock(&db.conn);
    db
}

fn hold_exclusive_lock(conn: &Connection) {
    conn.execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;")
        .unwrap();
}

fn refused(result: Result<(), SqliteClientError>) -> AbandonRefusal {
    match result {
        Err(SqliteClientError::AbandonRefused(_, refusal)) => refusal,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Returns the rows of every table, in a fixed order.
fn contents(conn: &Connection) -> Vec<(String, Vec<String>)> {
    let tables = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    tables
        .into_iter()
        .map(|table| {
            let mut stmt = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
            let columns = stmt.column_count();
            let mut rows = stmt
                .query_map([], |row| {
                    let values = (0..columns)
                        .map(|i| row.get::<_, Value>(i))
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok(format!("{values:?}"))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            rows.sort();
            (table, rows)
        })
        .collect()
}

#[test]
fn abandonment_restores_the_wallet() {
    for pool in POOLS {
        let unsent = Unsent::from_note(*pool);
        let file = unsent.write_file();
        let mut db = open_exclusive(file.path(), *unsent.st.network());
        let exp_contents = contents(&db.conn);

        let stored = unsent.store(&mut db);
        assert_ne!(contents(&db.conn), exp_contents);
        unsent.abandon(&mut db, stored, None).unwrap();
        assert_eq!(contents(&db.conn), exp_contents, "{pool:?}");

        // The same payment is new to the wallet again.
        let stored = unsent.store(&mut db);
        unsent.abandon(&mut db, stored, None).unwrap();
        assert_eq!(contents(&db.conn), exp_contents, "{pool:?}");
    }
}

#[test]
fn abandonment_restores_a_reservation() {
    for pool in POOLS {
        let unsent = Unsent::from_note(*pool);
        let file = unsent.write_file();
        let mut db = open_exclusive(file.path(), *unsent.st.network());
        let account = account_id(&unsent.st);

        let stored = unsent.store(&mut db);
        assert_eq!(db.get_locked_outputs(account).unwrap(), vec![]);
        unsent.abandon(&mut db, stored, Some(OWNER)).unwrap();

        let locked = db.get_locked_outputs(account).unwrap();
        let [note] = &locked[..] else {
            panic!("expected one locked note, got {locked:?}");
        };
        let lock_expiry = db
            .conn
            .query_row(
                &format!(
                    "SELECT lock_expiry_height FROM {}s WHERE lock_owner = ?1",
                    table_stem(*pool)
                ),
                [OWNER.as_bytes()],
                |row| row.get::<_, u32>(0),
            )
            .unwrap();
        assert_eq!(BlockHeight::from(lock_expiry), unsent.tx.expiry_height());
        assert!(db.unlock_output(note, OWNER).unwrap());
    }
}

#[test]
fn abandonment_rolls_back_on_error() {
    for pool in POOLS {
        let unsent = Unsent::from_note(*pool);
        let file = unsent.write_file();
        let mut db = open_exclusive(file.path(), *unsent.st.network());
        // The deletion of the payment is the last write of the abandonment.
        db.conn
            .execute_batch(
                "CREATE TRIGGER fail_abandon AFTER DELETE ON transactions
                 BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
            )
            .unwrap();
        let stored = unsent.store(&mut db);
        let exp_contents = contents(&db.conn);

        assert_matches!(
            unsent.abandon(&mut db, stored, Some(OWNER)),
            Err(SqliteClientError::DbError(_))
        );
        assert_eq!(contents(&db.conn), exp_contents, "{pool:?}");
    }
}

#[test]
fn abandonment_rolls_back_with_the_enclosing_transaction() {
    let unsent = Unsent::from_note(ShieldedPool::Sapling);
    let file = unsent.write_file();
    let mut db = open_exclusive(file.path(), *unsent.st.network());
    let account = account_id(&unsent.st);
    let stored = unsent.store(&mut db);
    let exp_contents = contents(&db.conn);

    let result = db.transactionally(|wdb| {
        wdb.abandon_initial_send(
            stored.send,
            account,
            &stored.raw,
            stored.changes,
            Some(OWNER),
        )?;
        Err::<(), _>(SqliteClientError::AccountUnknown)
    });
    assert_matches!(result, Err(SqliteClientError::AccountUnknown));
    assert_eq!(contents(&db.conn), exp_contents);
}

#[test]
fn an_abandoned_payment_is_detected_if_it_is_mined() {
    for pool in POOLS {
        let mut unsent = Unsent::from_note(*pool);
        let file = unsent.write_file();
        let account = account_id(&unsent.st);
        let mut db = open_exclusive(file.path(), *unsent.st.network());
        let stored = unsent.store(&mut db);
        unsent.abandon(&mut db, stored, None).unwrap();
        // The database that scans the chain is now the one that abandoned the payment.
        *unsent.st.wallet_mut().conn_mut() = db.conn;
        assert_eq!(unsent.st.get_total_balance(account), NOTE_VALUE);

        let (height, _) = unsent.st.generate_next_block_from_tx(1, &unsent.tx);
        unsent.st.scan_cached_blocks(height, 1);
        let mined = unsent.st.wallet().get_tx_height(unsent.tx.txid()).unwrap();
        assert_eq!(mined, Some(height));
        assert!(unsent.st.get_total_balance(account) < NOTE_VALUE);
    }
}

#[test]
fn abandonment_requires_the_counter_from_the_initial_commit() {
    let unsent = Unsent::from_note(ShieldedPool::Sapling);
    let file = unsent.write_file();
    let mut db = open_exclusive(file.path(), *unsent.st.network());
    let stored = unsent.store(&mut db);
    let exp_name = "renamed";
    db.set_account_name(account_id(&unsent.st), exp_name)
        .unwrap();

    let refusal = refused(unsent.abandon(&mut db, stored, None));
    assert_eq!(refusal, AbandonRefusal::WalletChanged);
    assert!(db.get_transaction(unsent.tx.txid()).unwrap().is_some());
}

#[test]
fn a_reopened_database_does_not_abandon_a_payment() {
    let unsent = Unsent::from_note(ShieldedPool::Sapling);
    let file = unsent.write_file();
    let mut db = open_exclusive(file.path(), *unsent.st.network());
    let stored = unsent.store(&mut db);
    drop(db);

    let mut db = open_exclusive(file.path(), *unsent.st.network());
    let refusal = refused(unsent.abandon(&mut db, stored, None));
    assert_eq!(refusal, AbandonRefusal::WalletChanged);
    // The payment is known now, so it cannot become an initial send again.
    let again = db.transactionally_with_extension(|_, ext| ext.initial_send(unsent.tx.txid()));
    assert_matches!(again, Err(SqliteClientError::TransactionKnown(txid)) if txid == unsent.tx.txid());
}

#[test]
fn an_exclusive_connection_shuts_out_other_connections() {
    for journal_mode in ["DELETE", "WAL"] {
        let unsent = Unsent::from_note(ShieldedPool::Sapling);
        let file = unsent.write_file();
        let mut db = open(file.path(), *unsent.st.network());
        db.conn
            .execute_batch(&format!("PRAGMA journal_mode = {journal_mode};"))
            .unwrap();
        hold_exclusive_lock(&db.conn);
        let stored = unsent.store(&mut db);

        let other = Connection::open(file.path()).unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap();
        let write = other.execute("UPDATE accounts SET name = 'other'", []);
        assert_matches!(
            write.map_err(|e| e.sqlite_error_code()),
            Err(Some(rusqlite::ErrorCode::DatabaseBusy)),
            "{journal_mode}"
        );
        unsent.abandon(&mut db, stored, None).unwrap();
    }
}

/// The checks see only the present state of the connection. The rest of the contract is on the
/// caller, as the documentation of [`WalletDb::abandon_initial_send`] says.
#[test]
fn abandonment_does_not_detect_an_earlier_loss_of_the_exclusive_lock() {
    let unsent = Unsent::from_note(ShieldedPool::Sapling);
    let file = unsent.write_file();
    let mut db = open(file.path(), *unsent.st.network());
    let stored = unsent.store(&mut db);
    let other = Connection::open(file.path()).unwrap();
    other
        .execute("UPDATE accounts SET name = 'other'", [])
        .unwrap();
    drop(other);

    hold_exclusive_lock(&db.conn);
    unsent.abandon(&mut db, stored, None).unwrap();
}

/// See [`abandonment_does_not_detect_an_earlier_loss_of_the_exclusive_lock`].
#[test]
fn abandonment_does_not_detect_a_replaced_connection_with_an_equal_counter() {
    let unsent = Unsent::from_note(ShieldedPool::Sapling);
    let file = unsent.write_file();
    let mut db = open_exclusive(file.path(), *unsent.st.network());
    let stored = unsent.store(&mut db);
    drop(db);

    let mut db = open_exclusive(file.path(), *unsent.st.network());
    while db.conn.total_changes() < stored.changes {
        db.conn
            .execute("UPDATE accounts SET name = 'other'", [])
            .unwrap();
    }
    unsent.abandon(&mut db, stored, None).unwrap();
}

#[test]
fn abandonment_requires_an_exclusive_connection_and_foreign_keys() {
    let unsent = Unsent::from_note(ShieldedPool::Sapling);
    let file = unsent.write_file();
    let mut db = open(file.path(), *unsent.st.network());
    let stored = unsent.store(&mut db);
    let refusal = refused(unsent.abandon(&mut db, stored, None));
    assert_eq!(refusal, AbandonRefusal::ConnectionNotExclusive);
    drop(db);

    let refusal = unsent.refusal_after(|db| {
        db.conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
    });
    assert_eq!(refusal, AbandonRefusal::ForeignKeysNotEnforced);
}

#[test]
fn abandonment_refuses_an_observed_payment() {
    for pool in POOLS {
        let unsent = Unsent::from_note(*pool);
        let txid = unsent.tx.txid();
        for status in [
            TransactionStatus::Mined(BlockHeight::from(unsent.target_height)),
            TransactionStatus::NotInMainChain,
        ] {
            let refusal =
                unsent.refusal_after(|db| db.set_transaction_status(txid, status).unwrap());
            assert_eq!(refusal, AbandonRefusal::NotPending, "{pool:?}");
        }
    }
}

#[test]
fn abandonment_refuses_another_encoding() {
    let unsent = Unsent::from_note(ShieldedPool::Sapling);
    let file = unsent.write_file();
    let mut db = open_exclusive(file.path(), *unsent.st.network());
    let mut stored = unsent.store(&mut db);
    *stored.raw.last_mut().unwrap() ^= 1;
    let refusal = refused(unsent.abandon(&mut db, stored, None));
    assert_eq!(refusal, AbandonRefusal::NotPending);
}

#[test]
fn abandonment_refuses_a_payment_with_a_descendant() {
    for pool in POOLS {
        let unsent = Unsent::from_note(*pool);
        let expiry_height = unsent.tx.expiry_height();
        // The payment has one output that the wallet received: its change.
        let refusal = unsent.refusal_after(|db| {
            let change_condition =
                "n.transaction_id = (SELECT MAX(id_tx) FROM transactions WHERE raw IS NOT NULL)";
            insert_spend(&db.conn, *pool, change_condition, expiry_height);
        });
        assert_eq!(refusal, AbandonRefusal::InputsNotReleasable, "{pool:?}");
    }

    let unsent = Unsent::from_note(ShieldedPool::Sapling);
    let refusal = unsent.refusal_after(|db| {
        db.conn
            .execute(
                "INSERT INTO transparent_spend_map
                     (spending_transaction_id, prevout_txid, prevout_output_index)
                 SELECT MIN(id_tx), ?1, 0 FROM transactions",
                [unsent.tx.txid().as_ref()],
            )
            .unwrap();
    });
    assert_eq!(refusal, AbandonRefusal::InputsNotReleasable);
}

#[test]
fn abandonment_refuses_an_input_with_an_unexpired_sibling_spend() {
    for pool in POOLS {
        let unsent = Unsent::from_note(*pool);
        // A transaction can be mined at its expiry height, but not above it.
        let last_unexpired = BlockHeight::from(unsent.target_height);
        let refusal = unsent.refusal_after(|db| {
            insert_spend(&db.conn, *pool, &input_condition(*pool), last_unexpired);
        });
        assert_eq!(refusal, AbandonRefusal::InputsNotReleasable, "{pool:?}");

        let file = unsent.write_file();
        let mut db = open_exclusive(file.path(), *unsent.st.network());
        let mut stored = unsent.store(&mut db);
        insert_spend(&db.conn, *pool, &input_condition(*pool), last_unexpired - 1);
        stored.changes = db.conn.total_changes();
        unsent.abandon(&mut db, stored, None).unwrap();
        // A reorganisation can revive the sibling, so the record of its spend must remain.
        let kind = table_stem(*pool);
        let sibling_spends = db
            .conn
            .query_row(
                &format!(
                    "SELECT COUNT(*) FROM {kind}_spends s
                     JOIN transactions t ON t.id_tx = s.transaction_id WHERE t.txid = ?1"
                ),
                [OTHER_TXID],
                |row| row.get::<_, usize>(0),
            )
            .unwrap();
        assert_eq!(sibling_spends, 1, "{pool:?}");
    }
}

#[test]
fn abandonment_refuses_inputs_that_are_not_the_callers() {
    for pool in POOLS {
        let unsent = Unsent::from_note(*pool);
        let kind = table_stem(*pool);
        let refusal = unsent.refusal_after(|db| {
            db.conn
                .execute(
                    &format!("UPDATE {kind}s SET lock_owner = ?1"),
                    [OWNER.as_bytes()],
                )
                .unwrap();
        });
        assert_eq!(refusal, AbandonRefusal::InputsNotReleasable, "{pool:?}");

        let refusal = unsent.refusal_after(|db| {
            db.conn
                .execute(&format!("DELETE FROM {kind}_spends"), [])
                .unwrap();
        });
        assert_eq!(refusal, AbandonRefusal::NoWalletInputs, "{pool:?}");

        let file = unsent.write_file();
        let mut db = open_exclusive(file.path(), *unsent.st.network());
        let stored = unsent.store(&mut db);
        let other_account = AccountUuid::from_uuid(uuid::Uuid::from_u128(1));
        let result = db.transactionally(|wdb| {
            wdb.abandon_initial_send(
                stored.send,
                other_account,
                &stored.raw,
                stored.changes,
                None,
            )
        });
        assert_eq!(refused(result), AbandonRefusal::InputsNotReleasable);
    }
}

#[test]
fn initial_send_requires_an_unknown_transaction() {
    let unsent = Unsent::from_note(ShieldedPool::Sapling);
    let txid = unsent.tx.txid();
    for evidence in [
        "INSERT INTO transactions (txid, min_observed_height) VALUES (?1, 0)",
        "INSERT INTO tx_retrieval_queue (txid, query_type) VALUES (?1, 0)",
        "INSERT INTO transparent_spend_map
             (spending_transaction_id, prevout_txid, prevout_output_index)
         SELECT MIN(id_tx), ?1, 0 FROM transactions",
    ] {
        let file = unsent.write_file();
        let mut db = open(file.path(), *unsent.st.network());
        assert_matches!(
            db.transactionally_with_extension(|_, ext| ext.initial_send(txid)),
            Ok(_)
        );
        db.conn.execute(evidence, [txid.as_ref()]).unwrap();
        let result = db.transactionally_with_extension(|_, ext| ext.initial_send(txid));
        assert_matches!(result, Err(SqliteClientError::TransactionKnown(known)) if known == txid);
    }
}

/// Storing a payment ends the search for other spends of its transparent inputs, so abandonment
/// must resume it.
#[cfg(feature = "transparent-inputs")]
#[test]
fn abandonment_resumes_the_search_for_transparent_spends() {
    let unsent = Unsent::new(wallet_with_utxo(), shield);
    let later_tip = BlockHeight::from(unsent.target_height);
    let requests_at_later_tip = |mut db: Db| {
        db.update_chain_tip(later_tip).unwrap();
        db.transaction_data_requests().unwrap()
    };
    let untouched = unsent.write_file();
    let exp_requests = requests_at_later_tip(open(untouched.path(), *unsent.st.network()));
    assert!(!exp_requests.is_empty());

    let file = unsent.write_file();
    let mut db = open_exclusive(file.path(), *unsent.st.network());
    let exp_contents = contents(&db.conn);
    let stored = unsent.store(&mut db);
    unsent.abandon(&mut db, stored, None).unwrap();
    assert_eq!(contents(&db.conn), exp_contents);
    assert_eq!(requests_at_later_tip(db), exp_requests);
}
