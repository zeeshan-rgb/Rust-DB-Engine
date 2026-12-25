//! Engine tests (design note §10): two sessions driven step by step in one thread,
//! waiting order and timeouts with threads, and money moving between accounts from
//! several threads while others check the total.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rustdb_catalog::{Column, DataType, Database, Value};
use rustdb_common::{Error, Result};
use rustdb_storage::MemFs;

use super::*;

const ACCOUNTS: i64 = 8;
const START: i64 = 1_000;

fn bank(fs: &MemFs) -> Engine {
    let mut db = Database::create_in(fs, Path::new("bank.rdb"), 64).unwrap();
    db.create_table(
        "accounts",
        vec![
            Column::new("id", DataType::Integer).primary_key(),
            Column::new("balance", DataType::Integer),
        ],
    )
    .unwrap();
    for id in 0..ACCOUNTS {
        db.insert("accounts", vec![Value::Integer(id), Value::Integer(START)])
            .unwrap();
    }
    Engine::new(db, Path::new("bank.rdb"))
}

fn balance(db: &mut Database, id: i64) -> Result<i64> {
    let rid = db
        .find_by_primary_key("accounts", &Value::Integer(id))?
        .expect("account exists");
    match db.get("accounts", rid)?.expect("row exists")[1] {
        Value::Integer(b) => Ok(b),
        ref other => panic!("balance {other:?}"),
    }
}

fn set_balance(db: &mut Database, id: i64, value: i64) -> Result<()> {
    let rid = db
        .find_by_primary_key("accounts", &Value::Integer(id))?
        .expect("account exists");
    db.update(
        "accounts",
        rid,
        vec![Value::Integer(id), Value::Integer(value)],
    )?;
    Ok(())
}

fn total(db: &mut Database) -> Result<i64> {
    let mut scan = db.scan("accounts")?;
    let mut sum = 0;
    while let Some((_, row)) = scan.next(db)? {
        if let Value::Integer(b) = row[1] {
            sum += b;
        }
    }
    Ok(sum)
}

fn no_wait(engine: &Engine) -> Connection {
    let mut c = engine.connect();
    c.set_busy_timeout(Duration::ZERO);
    c
}

fn is_busy<T: std::fmt::Debug>(result: Result<T>) -> bool {
    matches!(result, Err(Error::Busy(_)))
}

#[test]
fn a_reader_sees_the_last_commit_and_a_second_writer_is_busy() {
    let fs = MemFs::new();
    let engine = bank(&fs);
    let mut a = no_wait(&engine);
    let mut b = no_wait(&engine);
    a.begin().unwrap();
    a.write(|db| set_balance(db, 0, 1)).unwrap();
    assert_eq!(
        a.read(|db| balance(db, 0)).unwrap(),
        1,
        "A sees its own change"
    );
    assert_eq!(
        b.read(|db| balance(db, 0)).unwrap(),
        START,
        "B: no dirty read"
    );
    assert!(
        is_busy(b.write(|db| set_balance(db, 1, 2))),
        "one writer at a time"
    );
    assert!(is_busy(b.begin()));
    assert!(!b.in_transaction());
    assert!(is_busy(b.exclusive(|db| db.check_tables())));
    a.commit().unwrap();
    assert_eq!(b.read(|db| balance(db, 0)).unwrap(), 1, "committed now");
    b.write(|db| set_balance(db, 1, 2)).unwrap();
    assert_eq!(a.read(|db| balance(db, 1)).unwrap(), 2);
    b.exclusive(|db| db.check_tables()).unwrap();
}

#[test]
fn uncommitted_tables_are_invisible_and_changes_refused_while_reading() {
    let fs = MemFs::new();
    let engine = bank(&fs);
    let mut a = no_wait(&engine);
    let mut b = no_wait(&engine);
    a.begin().unwrap();
    a.write(|db| {
        db.create_table("secret", vec![Column::new("x", DataType::Integer)])?;
        db.drop_table("accounts")
    })
    .unwrap();
    let tables = b
        .read(|db| {
            Ok(db
                .tables()
                .iter()
                .map(|t| t.name.clone())
                .collect::<Vec<_>>())
        })
        .unwrap();
    assert_eq!(tables, vec!["accounts"]);
    assert_eq!(b.read(total).unwrap(), ACCOUNTS * START);
    // A read that tries to change something is refused, with or without a writer.
    let err = b.read(|db| set_balance(db, 0, 5)).unwrap_err();
    assert!(err.to_string().contains("only reading"), "{err}");
    a.rollback().unwrap();
    let err = b.read(|db| set_balance(db, 0, 5)).unwrap_err();
    assert!(err.to_string().contains("only reading"), "{err}");
    assert_eq!(a.read(total).unwrap(), ACCOUNTS * START, "rolled back");
}

#[test]
fn a_dropped_connection_rolls_back_and_frees_the_token() {
    let fs = MemFs::new();
    let engine = bank(&fs);
    let mut a = no_wait(&engine);
    a.begin().unwrap();
    a.write(|db| set_balance(db, 0, 0)).unwrap();
    let mut b = no_wait(&engine);
    assert!(is_busy(b.begin()));
    drop(a);
    b.begin().unwrap();
    assert_eq!(
        b.read(|db| balance(db, 0)).unwrap(),
        START,
        "A's change is gone"
    );
    b.commit().unwrap();
}

#[test]
fn a_failed_statement_inside_a_transaction_keeps_the_transaction_and_the_token() {
    let fs = MemFs::new();
    let engine = bank(&fs);
    let mut a = no_wait(&engine);
    let mut b = no_wait(&engine);
    a.begin().unwrap();
    a.write(|db| set_balance(db, 0, 10)).unwrap();
    let err = a
        .write(|db| {
            set_balance(db, 1, 0)?;
            Err::<(), _>(Error::InvalidInput("half way".into()))
        })
        .unwrap_err();
    assert!(err.to_string().contains("half way"));
    assert!(a.in_transaction());
    assert!(is_busy(b.begin()), "A still holds the token");
    a.commit().unwrap();
    assert_eq!(b.read(|db| balance(db, 0)).unwrap(), 10);
    assert_eq!(b.read(|db| balance(db, 1)).unwrap(), START, "undone");
    // A failed statement outside a transaction gives the token back too.
    let err = b.write(|db| {
        set_balance(db, 2, 0)?;
        Err::<(), _>(Error::InvalidInput("no".into()))
    });
    assert!(err.is_err());
    a.begin().unwrap();
    assert_eq!(a.read(|db| balance(db, 2)).unwrap(), START);
    a.rollback().unwrap();
}

#[test]
fn misuse_is_refused_and_changes_nothing() {
    let fs = MemFs::new();
    let engine = bank(&fs);
    let mut a = no_wait(&engine);
    assert!(a
        .commit()
        .unwrap_err()
        .to_string()
        .contains("no transaction is open"));
    assert!(a.rollback().is_err());
    a.begin().unwrap();
    assert!(a.begin().unwrap_err().to_string().contains("already open"));
    assert!(a.in_transaction());
    let err = a.exclusive(|db| db.check_tables()).unwrap_err();
    assert!(
        err.to_string().contains("COMMIT or ROLLBACK first"),
        "{err}"
    );
    a.rollback().unwrap();
    a.exclusive(|db| db.check_tables()).unwrap();
}

#[test]
fn waiters_get_the_token_in_the_order_they_asked() {
    let fs = MemFs::new();
    let engine = bank(&fs);
    let mut holder = engine.connect();
    holder.begin().unwrap();
    let (tx, rx) = mpsc::channel();
    let mut threads = Vec::new();
    for n in 0..4i64 {
        let shared = engine.clone();
        let tx = tx.clone();
        threads.push(thread::spawn(move || {
            let mut c = shared.connect();
            c.set_busy_timeout(Duration::from_secs(30));
            tx.send(("asked", n)).unwrap();
            c.write(|db| set_balance(db, 0, n)).unwrap();
            tx.send(("wrote", n)).unwrap();
        }));
        // Wait until this thread is queued before starting the next.
        assert_eq!(rx.recv().unwrap(), ("asked", n));
        let queued = |e: &Engine| e.shared.queues().writer.waiting.len();
        let start = Instant::now();
        while queued(&engine) < (n + 1) as usize {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "thread {n} never queued"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
    holder.commit().unwrap();
    let order: Vec<i64> = (0..4).map(|_| rx.recv().unwrap().1).collect();
    assert_eq!(order, vec![0, 1, 2, 3]);
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(
        holder.read(|db| balance(db, 0)).unwrap(),
        3,
        "the last waiter wrote last"
    );
}

#[test]
fn a_waiter_gives_up_after_its_busy_timeout_and_leaves_the_queue() {
    let fs = MemFs::new();
    let engine = bank(&fs);
    let mut holder = engine.connect();
    holder.begin().unwrap();
    let mut waiter = engine.connect();
    waiter.set_busy_timeout(Duration::from_millis(50));
    let start = Instant::now();
    let err = waiter.write(|db| set_balance(db, 0, 0)).unwrap_err();
    assert!(start.elapsed() >= Duration::from_millis(50));
    assert!(matches!(err, Error::Busy(_)), "{err}");
    assert!(err
        .to_string()
        .contains("another session has an open transaction"));
    assert!(engine.shared.queues().writer.waiting.is_empty());
    holder.commit().unwrap();
    // A waiter that asks while the token is free gets it at once, even with no wait.
    waiter.set_busy_timeout(Duration::ZERO);
    waiter.write(|db| set_balance(db, 0, 0)).unwrap();
    // A timeout too long for the clock waits as long as it takes.
    holder.begin().unwrap();
    let engine2 = engine.clone();
    let t = thread::spawn(move || {
        let mut c = engine2.connect();
        c.set_busy_timeout(Duration::MAX);
        c.write(|db| set_balance(db, 0, 9))
    });
    thread::sleep(Duration::from_millis(30));
    holder.commit().unwrap();
    t.join().unwrap().unwrap();
}

#[test]
fn a_waiter_timing_out_leaves_the_others_waiting_in_order() {
    let fs = MemFs::new();
    let engine = bank(&fs);
    let mut holder = engine.connect();
    holder.begin().unwrap();
    let queued = |e: &Engine| e.shared.queues().writer.waiting.len();
    let (tx, rx) = mpsc::channel();
    let mut threads = Vec::new();
    // Thread 0 waits 30 s, thread 1 only 100 ms, thread 2 waits 30 s.
    for (n, wait) in [(0i64, 30_000u64), (1, 100), (2, 30_000)] {
        let shared = engine.clone();
        let tx = tx.clone();
        threads.push(thread::spawn(move || {
            let mut c = shared.connect();
            c.set_busy_timeout(Duration::from_millis(wait));
            let result = c.write(|db| set_balance(db, 0, n));
            tx.send((n, result.is_ok())).unwrap();
        }));
        let start = Instant::now();
        while queued(&engine) < (n + 1) as usize {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "thread {n} never queued"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
    // Thread 1 gives up; the other two stay queued.
    assert_eq!(rx.recv().unwrap(), (1, false));
    assert_eq!(queued(&engine), 2, "only the waiter that timed out left");
    holder.commit().unwrap();
    assert_eq!(rx.recv().unwrap(), (0, true));
    assert_eq!(rx.recv().unwrap(), (2, true));
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(holder.read(|db| balance(db, 0)).unwrap(), 2);
}

#[test]
fn money_moved_from_many_threads_is_never_lost_and_never_seen_half_moved() {
    // Writers move money between accounts in transactions (read both balances, write
    // both), sometimes rolling back or failing as busy. Readers sum all balances in
    // single statements meanwhile: every sum must equal the starting total (a
    // statement sees one committed state), and the final balances must equal the
    // start plus the committed moves (no lost update).
    let fs = MemFs::new();
    let engine = bank(&fs);
    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..2 {
        let engine = engine.clone();
        let stop = Arc::clone(&stop);
        readers.push(thread::spawn(move || {
            let mut c = engine.connect();
            let mut sums = 0;
            while !stop.load(Ordering::Relaxed) {
                assert_eq!(c.read(total).unwrap(), ACCOUNTS * START, "a half-moved sum");
                sums += 1;
            }
            sums
        }));
    }
    let mut writers = Vec::new();
    for w in 0..4u64 {
        let engine = engine.clone();
        writers.push(thread::spawn(move || {
            let mut c = engine.connect();
            // Short enough that some transfers give up as busy.
            c.set_busy_timeout(Duration::from_millis(if w == 0 { 0 } else { 200 }));
            let mut rng = 0x9E37_79B9_7F4A_7C15u64 ^ (w + 1);
            let mut next = move |n: u64| {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                rng % n
            };
            let mut net = vec![0i64; ACCOUNTS as usize];
            let (mut committed, mut busy) = (0, 0);
            for _ in 0..150 {
                let from = next(ACCOUNTS as u64) as i64;
                let to = (from + 1 + next(ACCOUNTS as u64 - 1) as i64) % ACCOUNTS;
                let amount = next(50) as i64 + 1;
                match c.begin() {
                    Err(Error::Busy(_)) => {
                        busy += 1;
                        continue;
                    }
                    other => other.unwrap(),
                }
                let f = c.read(|db| balance(db, from)).unwrap();
                c.write(|db| set_balance(db, from, f - amount)).unwrap();
                let t = c.read(|db| balance(db, to)).unwrap();
                c.write(|db| set_balance(db, to, t + amount)).unwrap();
                if next(5) == 0 {
                    c.rollback().unwrap();
                } else {
                    c.commit().unwrap();
                    net[from as usize] -= amount;
                    net[to as usize] += amount;
                    committed += 1;
                }
            }
            (net, committed, busy)
        }));
    }
    let mut net = vec![0i64; ACCOUNTS as usize];
    let (mut committed, mut busy) = (0, 0);
    for w in writers {
        let (n, c, b) = w.join().unwrap();
        for (total, part) in net.iter_mut().zip(n) {
            *total += part;
        }
        committed += c;
        busy += b;
    }
    stop.store(true, Ordering::Relaxed);
    let sums: u64 = readers.into_iter().map(|r| r.join().unwrap()).sum();
    assert!(
        committed > 100,
        "only {committed} transfers committed, {busy} busy, {sums} sums read"
    );
    assert!(sums > 10, "readers ran only {sums} times");
    // Timing decides how many were busy; the point is that it changes nothing.
    let mut c = engine.connect();
    for id in 0..ACCOUNTS {
        assert_eq!(
            c.read(|db| balance(db, id)).unwrap(),
            START + net[id as usize],
            "account {id}"
        );
    }
    c.exclusive(|db| db.check_tables()).unwrap();
    drop(c);
    engine.close().unwrap();
    // Everything committed is in the file.
    let mut db = Database::open_in(&fs, Path::new("bank.rdb"), 64).unwrap();
    assert_eq!(total(&mut db).unwrap(), ACCOUNTS * START);
    assert_eq!(balance(&mut db, 0).unwrap(), START + net[0]);
}

#[test]
fn the_engine_closes_with_its_last_handle() {
    let fs = MemFs::new();
    let engine = bank(&fs);
    let other = engine.clone();
    let mut c = engine.connect();
    c.write(|db| set_balance(db, 0, 7)).unwrap();
    engine.close().unwrap(); // others remain: still open
    assert_eq!(c.read(|db| balance(db, 0)).unwrap(), 7);
    drop(c);
    other.close().unwrap(); // the last: closed, checkpointed
    let mut db = Database::open_in(&fs, Path::new("bank.rdb"), 64).unwrap();
    assert_eq!(balance(&mut db, 0).unwrap(), 7);
    assert_eq!(
        db.log_report().transactions,
        0,
        "a clean close leaves no log"
    );
}

#[test]
fn a_failed_commit_drops_the_transaction_and_frees_the_token() {
    let fs = MemFs::new();
    let engine = bank(&fs);
    let mut a = no_wait(&engine);
    let mut b = no_wait(&engine);
    a.begin().unwrap();
    a.write(|db| set_balance(db, 0, 1)).unwrap();
    fs.fail_after(0);
    assert!(matches!(a.commit(), Err(Error::Io(_))));
    fs.fail_never();
    assert!(!a.in_transaction());
    // B gets the token. After a failed log write the database refuses everything until
    // it is opened again (Phase 6), so B is told that, not that a session is busy.
    let err = b.write(|db| set_balance(db, 1, 5)).unwrap_err();
    assert!(matches!(err, Error::Io(_)), "{err}");
    let err = b.read(|db| balance(db, 0)).unwrap_err();
    assert!(matches!(err, Error::Io(_)), "{err}");
    // Opened again, nothing of A's transaction is left.
    drop((a, b, engine));
    let mut db = Database::open_in(&fs, Path::new("bank.rdb"), 64).unwrap();
    assert_eq!(balance(&mut db, 0).unwrap(), START);
    assert_eq!(total(&mut db).unwrap(), ACCOUNTS * START);
}

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn turns_are_given_in_the_order_they_were_asked_for() {
    let fs = MemFs::new();
    let engine = bank(&fs);
    let order = Arc::new(Mutex::new(Vec::new()));
    let turns = |e: &Engine| e.shared.queues().turn.waiting.len();
    let mut holder = engine.connect();
    let threads: Vec<_> = holder
        .read(|_| {
            // Holding the turn: the others queue behind it, readers and writers alike.
            let mut threads = Vec::new();
            for n in 0..6usize {
                let (shared, order) = (engine.clone(), Arc::clone(&order));
                threads.push(thread::spawn(move || {
                    let mut c = shared.connect();
                    // Twice, the second time at once after the first.
                    for _ in 0..2 {
                        let done = |_: &mut Database| {
                            order.lock().unwrap().push(n);
                            Ok(())
                        };
                        if n == 3 {
                            c.write(done).unwrap();
                        } else {
                            c.read(done).unwrap();
                        }
                    }
                }));
                until("in line", || turns(&engine) == n + 1);
            }
            Ok(threads)
        })
        .unwrap();
    for t in threads {
        t.join().unwrap();
    }
    let order = order.lock().unwrap();
    assert_eq!(order[..6], [0, 1, 2, 3, 4, 5], "all of {order:?}");
    assert_eq!(turns(&engine), 0);
    assert_eq!(engine.shared.queues().turn.holder, None);
}

#[test]
fn busy_readers_pass_nobody_over() {
    // While one connection waits for one turn, no other can have more than the turn
    // that was running and one asked for before it.
    let fs = MemFs::new();
    let engine = bank(&fs);
    let stop = Arc::new(AtomicBool::new(false));
    let turns = Arc::new(std::sync::atomic::AtomicU64::new(0));
    const READERS: u64 = 4;
    let readers: Vec<_> = (0..READERS)
        .map(|_| {
            let (engine, stop, turns) = (engine.clone(), Arc::clone(&stop), Arc::clone(&turns));
            thread::spawn(move || {
                let mut c = engine.connect();
                while !stop.load(Ordering::Relaxed) {
                    c.read(|db| {
                        turns.fetch_add(1, Ordering::SeqCst);
                        total(db)
                    })
                    .unwrap();
                }
            })
        })
        .collect();
    until("readers run", || turns.load(Ordering::SeqCst) > 100);
    let mut c = engine.connect();
    for _ in 0..200 {
        // Ask from inside the queue lock's order: count from when it is in line.
        let me = thread::current().id();
        let watcher = {
            let (engine, turns) = (engine.clone(), Arc::clone(&turns));
            thread::spawn(move || {
                let start = Instant::now();
                loop {
                    let queues = engine.shared.queues();
                    if queues.turn.waiting.iter().any(|(_, t)| t.id() == me) {
                        return Some(turns.load(Ordering::SeqCst));
                    }
                    drop(queues);
                    if start.elapsed() > Duration::from_millis(5) {
                        return None; // It got its turn before we looked.
                    }
                }
            })
        };
        let at = c.read(|_| Ok(turns.load(Ordering::SeqCst))).unwrap();
        if let Some(asked) = watcher.join().unwrap() {
            assert!(at - asked <= READERS + 1, "{} went first", at - asked);
        }
    }
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
}

#[test]
fn a_waiting_call_can_be_stopped_and_leaves_the_line() {
    let fs = MemFs::new();
    let engine = bank(&fs);
    let mut holder = engine.connect();
    // For the writer token.
    holder.begin().unwrap();
    let signal = StopSignal::new();
    let waiter = |signal: &StopSignal, write: bool| {
        let (engine, signal) = (engine.clone(), signal.clone());
        thread::spawn(move || {
            let mut c = engine.connect();
            c.set_busy_timeout(Duration::from_secs(60));
            c.set_stop_signal(signal);
            if write {
                c.write(|db| set_balance(db, 0, 1))
            } else {
                c.read(|_| Ok(()))
            }
        })
    };
    let t = waiter(&signal, true);
    until("in line", || {
        engine.shared.queues().writer.waiting.len() == 1
    });
    signal.stop();
    let err = t.join().unwrap().unwrap_err();
    assert!(matches!(err, Error::Stopped(_)), "{err}");
    assert!(engine.shared.queues().writer.waiting.is_empty());
    // For a turn.
    let signal = StopSignal::new();
    holder
        .read(|_| {
            let t = waiter(&signal, false);
            until("in line", || engine.shared.queues().turn.waiting.len() == 1);
            signal.stop();
            assert!(matches!(t.join().unwrap(), Err(Error::Stopped(_))));
            assert!(engine.shared.queues().turn.waiting.is_empty());
            Ok(())
        })
        .unwrap();
    holder.commit().unwrap();
}

#[test]
fn stopped_statements_are_undone_and_commit_is_never_stopped() {
    let fs = MemFs::new();
    let engine = bank(&fs);
    let mut c = engine.connect();
    c.begin().unwrap();
    c.write(|db| set_balance(db, 0, 1)).unwrap();
    // The limit runs from the turn, and covers one call.
    c.set_time_limit(Some(Duration::from_millis(20)));
    let err = c
        .write(|db| {
            set_balance(db, 1, 1)?;
            loop {
                total(db)?;
            }
            #[allow(unreachable_code)]
            Ok(())
        })
        .unwrap_err();
    assert!(err.to_string().contains("time limit of 20 ms"), "{err}");
    assert!(c.in_transaction());
    c.set_time_limit(None);
    assert_eq!(c.read(|db| balance(db, 0)).unwrap(), 1, "kept");
    assert_eq!(c.read(|db| balance(db, 1)).unwrap(), START, "undone");
    let signal = StopSignal::new();
    c.set_stop_signal(signal.clone());
    signal.stop();
    assert!(matches!(c.read(total), Err(Error::Stopped(_))));
    c.commit().unwrap();
    let mut other = engine.connect();
    assert_eq!(other.read(|db| balance(db, 0)).unwrap(), 1);
    assert!(matches!(c.begin(), Err(Error::Stopped(_))));
    assert!(!c.in_transaction());
    // The token was given back.
    other.set_busy_timeout(Duration::ZERO);
    other.write(|db| set_balance(db, 0, 2)).unwrap();
}

#[test]
fn waiting_does_not_count_towards_the_time_limit() {
    let fs = MemFs::new();
    let engine = bank(&fs);
    let mut holder = engine.connect();
    holder
        .read(|_| {
            let shared = engine.clone();
            let t = thread::spawn(move || {
                let mut c = shared.connect();
                c.set_time_limit(Some(Duration::from_millis(500)));
                c.read(total)
            });
            until("in line", || engine.shared.queues().turn.waiting.len() == 1);
            thread::sleep(Duration::from_millis(700));
            Ok(t)
        })
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
}

#[test]
fn after_a_panic_every_session_is_refused_at_once() {
    let fs = MemFs::new();
    let engine = bank(&fs);
    let mut other = engine.connect();
    assert!(!engine.is_stopped());
    let shared = engine.clone();
    let panicking = thread::spawn(move || {
        let mut c = shared.connect();
        c.begin().unwrap();
        let _ = c.write(|db| -> Result<()> {
            set_balance(db, 0, 0)?;
            // Someone waits for the turn, and someone for the token.
            until("both in line", || {
                let queues = shared.shared.queues();
                queues.turn.waiting.len() == 1 && queues.writer.waiting.len() == 1
            });
            panic!("deliberate, for the test");
        });
    });
    until("the writer runs", || {
        engine.shared.queues().writer.holder.is_some()
    });
    let writer = {
        let engine = engine.clone();
        thread::spawn(move || {
            let mut c = engine.connect();
            c.set_busy_timeout(Duration::from_secs(60));
            c.write(|db| set_balance(db, 1, 1))
        })
    };
    let err = other.read(total).unwrap_err();
    assert!(err.to_string().contains("internal error"), "{err}");
    let err = writer.join().unwrap().unwrap_err();
    assert!(err.to_string().contains("internal error"), "{err}");
    assert!(panicking.join().is_err());
    assert!(engine.is_stopped());
    drop((other, engine));
    let mut db = Database::open_in(&fs, Path::new("bank.rdb"), 64).unwrap();
    assert_eq!(total(&mut db).unwrap(), ACCOUNTS * START);
}

#[test]
fn users_are_known_without_a_turn_as_of_the_last_commit() {
    let engine = bank(&MemFs::new());
    let mut a = engine.connect();
    let names = || {
        let users = engine.users();
        ["root", "ann"].map(|name| users.get(name).is_ok())
    };
    a.write(|db| db.create_user("root", "hash", true)).unwrap();
    assert_eq!(names(), [true, false]);
    a.begin().unwrap();
    a.write(|db| db.create_user("ann", "hash", false)).unwrap();
    assert_eq!(names(), [true, false], "not committed yet");
    a.rollback().unwrap();
    assert_eq!(names(), [true, false]);
    a.begin().unwrap();
    a.write(|db| db.create_user("ann", "hash", false)).unwrap();
    a.commit().unwrap();
    assert_eq!(names(), [true, true]);
    // While another session's statement runs.
    a.read(|_| {
        assert_eq!(names(), [true, true]);
        Ok(())
    })
    .unwrap();
}
