//! `psdb`: an interactive shell over an embedded PalimpsestDB.
//!
//! Values are written as MongoDB relaxed Extended JSON, e.g.
//! `{"_id": {"$uuid": "0192f3a8-..."}, "n": 1}`. With `--data-dir <path>`
//! every commit is durable in that directory (a WAL and a `fjall` Storage
//! Engine); without it, everything is lost on exit.
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a shell talks to the terminal"
)]

use std::io::{self, BufRead, IsTerminal};
use std::path::PathBuf;

use bson::{Binary, Bson, Document, spec::BinarySubtype};
use psdb_core::{CollectionPath, FieldPath, FieldSchema, FieldType, IndexState, Node, Transaction};
use psdb_storage::StorageEngine;
use psdb_storage_fjall::FjallEngine;
use psdb_storage_memory::MemoryEngine;
use rustyline::DefaultEditor;
use rustyline::error::ReadlineError;
use serde_json::{Value, json};
use uuid::Uuid;

const HELP: &str = "\
Namespaces and collections
  namespaces                   list namespaces
  create-ns <ns>               create a namespace
  drop-ns <ns>                 drop a namespace
  colls <ns>                   list collections
  create-coll <ns>.<coll>      create a collection
  drop-coll <ns>.<coll>        drop a collection

Documents (values are relaxed Extended JSON)
  insert <ns>.<coll> <doc>             insert; prints the _id
  get <ns>.<coll> <id>                 print the document with this _id
  replace <ns>.<coll> <id> <doc>       replace the whole document
  delete <ns>.<coll> <id>              delete the document
  find <ns>.<coll> [filter]            print matching documents

Schema and indexes (types: int double string date bool objectId binary)
  schema <ns>.<coll>                     list declared field types
  set-type <ns>.<coll> <path> <type> [strict]
                                         declare a field's type; strict rejects other types
  unset-type <ns>.<coll> <path>          remove a field's declaration
  indexes <ns>.<coll>                    list indexes
  create-index <ns>.<coll> <path> [unique]
                                         index a declared field (unique needs strict);
                                         inside a transaction, only on an empty collection
  drop-index <ns>.<coll> <path>          drop the index on a field

Transactions (without begin, every command commits on its own)
  begin                        start a transaction
  commit                       commit it
  abort                        discard it

Maintenance
  gc                           remove old versions no open transaction can read
  checkpoint                   flush the engine and empty the WAL (needs --data-dir)

  help                         show this help
  quit                         exit (without --data-dir, all data is lost)";

const USAGE: &str = "usage: psdb [--data-dir <path>]";

enum Outcome {
    Continue,
    Quit,
}

fn main() {
    let data_dir = match parse_args(std::env::args().skip(1)) {
        Ok(dir) => dir,
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            std::process::exit(2);
        }
    };
    match &data_dir {
        Some(dir) => run(
            Node::open(dir, FjallEngine::open),
            &format!("data in {}", dir.display()),
        ),
        None => run(Node::new(MemoryEngine::new()), "in-memory"),
    }
}

/// Run the shell over the Node `opened`, or exit if it failed to open.
/// `mode` says where its data lives, for messages.
fn run<E: StorageEngine>(opened: psdb_core::Result<Node<E>>, mode: &str) {
    let node = match opened {
        Ok(node) => node,
        Err(e) => {
            eprintln!("error: opening ({mode}): {e}");
            std::process::exit(1);
        }
    };
    let mut txn: Option<Transaction<'_, E>> = None;
    let mut input = Input::open();
    if matches!(input, Input::Terminal(_)) {
        println!(
            "PalimpsestDB v{} ({mode}). Type `help` for commands.",
            env!("CARGO_PKG_VERSION")
        );
    }

    loop {
        let prompt = if txn.is_some() {
            "psdb(txn)> "
        } else {
            "psdb> "
        };
        let Some(line) = input.next_line(prompt) else {
            break;
        };
        match execute(&node, &mut txn, line.trim()) {
            Ok(Outcome::Continue) => {}
            Ok(Outcome::Quit) => break,
            Err(message) => {
                eprintln!("error: {message}");
                // A script must not run on after a failed step: an open
                // Transaction would commit the rest of its writes.
                if matches!(input, Input::Piped(_)) {
                    std::process::exit(1);
                }
            }
        }
    }
    if txn.is_some() {
        eprintln!("warning: the open transaction was aborted; `commit` it to keep its writes");
        // A script that forgot to commit did not do its job.
        if matches!(input, Input::Piped(_)) {
            std::process::exit(1);
        }
    }
}

/// The `--data-dir` path, if given.
fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Option<PathBuf>, String> {
    let mut data_dir = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                let dir = args.next().ok_or("--data-dir needs a path")?;
                data_dir = Some(PathBuf::from(dir));
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(data_dir)
}

/// Where commands come from: a line editor with history on a terminal,
/// plain lines when input is piped (`psdb < script.txt`).
enum Input {
    Terminal(Box<DefaultEditor>),
    Piped(io::StdinLock<'static>),
}

impl Input {
    fn open() -> Self {
        if io::stdin().is_terminal() {
            match DefaultEditor::new() {
                Ok(editor) => return Input::Terminal(Box::new(editor)),
                Err(e) => eprintln!("warning: line editing unavailable: {e}"),
            }
        }
        Input::Piped(io::stdin().lock())
    }

    /// The next line, or `None` at end of input (Ctrl-D).
    fn next_line(&mut self, prompt: &str) -> Option<String> {
        match self {
            Input::Terminal(editor) => loop {
                match editor.readline(prompt) {
                    Ok(line) => {
                        if !line.trim().is_empty() {
                            // Failing to record history is harmless.
                            let _ = editor.add_history_entry(line.as_str());
                        }
                        return Some(line);
                    }
                    // Ctrl-C discards the current line, like most shells.
                    Err(ReadlineError::Interrupted) => {}
                    Err(ReadlineError::Eof) => return None,
                    Err(e) => {
                        eprintln!("error: reading input: {e}");
                        return None;
                    }
                }
            },
            Input::Piped(stdin) => {
                let mut line = String::new();
                match stdin.read_line(&mut line) {
                    Ok(0) => None,
                    Ok(_) => Some(line),
                    Err(e) => {
                        // Not the end of the script, so stop as any failed
                        // step does.
                        eprintln!("error: reading input: {e}");
                        std::process::exit(1);
                    }
                }
            }
        }
    }
}

fn execute<'node, E: StorageEngine>(
    node: &'node Node<E>,
    txn: &mut Option<Transaction<'node, E>>,
    line: &str,
) -> Result<Outcome, String> {
    let (command, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let rest = rest.trim();
    match command {
        "" => {}
        "help" => println!("{HELP}"),
        "quit" | "exit" => return Ok(Outcome::Quit),

        "begin" => {
            if txn.is_some() {
                return Err("a transaction is already open; commit or abort it first".into());
            }
            *txn = Some(node.begin_transaction());
        }
        "commit" => {
            let open = txn.take().ok_or("no open transaction")?;
            let ts = open.commit().map_err(message)?;
            println!("committed at {ts}");
        }
        "abort" => {
            txn.take().ok_or("no open transaction")?.abort();
            println!("aborted");
        }

        #[expect(
            clippy::redundant_closure_for_method_calls,
            reason = "the suggested `Transaction::list_namespaces` does not compile: \
            a method path cannot accept a Transaction of any lifetime, as `with_txn` requires"
        )]
        "namespaces" => print_names(&with_txn(node, txn, |t| t.list_namespaces())?),
        "create-ns" => with_txn(node, txn, |t| t.create_namespace(rest))?,
        "drop-ns" => with_txn(node, txn, |t| t.drop_namespace(rest))?,
        "colls" => print_names(&with_txn(node, txn, |t| t.list_collections(rest))?),
        "create-coll" => {
            let coll = collection_path(rest)?;
            with_txn(node, txn, |t| t.create_collection(&coll))?;
        }
        "drop-coll" => {
            let coll = collection_path(rest)?;
            with_txn(node, txn, |t| t.drop_collection(&coll))?;
        }

        "insert" => insert(node, txn, rest)?,
        "get" => get(node, txn, rest)?,
        "replace" => replace(node, txn, rest)?,
        "delete" => delete(node, txn, rest)?,
        "find" => find(node, txn, rest)?,

        "schema" => schema(node, txn, rest)?,
        "set-type" => set_type(node, txn, rest)?,
        "unset-type" => unset_type(node, txn, rest)?,
        "indexes" => indexes(node, txn, rest)?,
        "create-index" => create_index(node, txn, rest)?,
        "drop-index" => drop_index(node, txn, rest)?,

        "gc" => {
            let stats = node.collect_garbage().map_err(message)?;
            println!(
                "removed {} versions ({} tombstones); reclaimed {} collections, {} indexes",
                stats.versions_removed,
                stats.tombstones_removed,
                stats.collections_reclaimed,
                stats.indexes_reclaimed
            );
        }

        "checkpoint" => {
            let up_to = node.checkpoint().map_err(message)?;
            println!("checkpointed up to commit {up_to}");
        }

        other => return Err(format!("unknown command {other:?}; type `help`")),
    }
    Ok(Outcome::Continue)
}

fn insert<'node, E: StorageEngine>(
    node: &'node Node<E>,
    txn: &mut Option<Transaction<'node, E>>,
    rest: &str,
) -> Result<(), String> {
    let (coll, args) = split_collection_path(rest)?;
    let [doc] = values::<1>(args)?;
    let doc = as_document(doc)?;
    let id = with_txn(node, txn, |t| t.insert(&coll, doc))?;
    println!("{}", to_json(id));
    Ok(())
}

fn get<'node, E: StorageEngine>(
    node: &'node Node<E>,
    txn: &mut Option<Transaction<'node, E>>,
    rest: &str,
) -> Result<(), String> {
    let (coll, args) = split_collection_path(rest)?;
    let [id] = values::<1>(args)?;
    match with_txn(node, txn, |t| t.get(&coll, &id))? {
        Some(doc) => println!("{}", to_json(Bson::Document(doc))),
        None => not_found(&id),
    }
    Ok(())
}

fn replace<'node, E: StorageEngine>(
    node: &'node Node<E>,
    txn: &mut Option<Transaction<'node, E>>,
    rest: &str,
) -> Result<(), String> {
    let (coll, args) = split_collection_path(rest)?;
    let [id, doc] = values::<2>(args)?;
    let doc = as_document(doc)?;
    let replaced = with_txn(node, txn, |t| t.replace(&coll, &id, doc))?;
    if replaced {
        println!("replaced");
    } else {
        not_found(&id);
    }
    Ok(())
}

fn delete<'node, E: StorageEngine>(
    node: &'node Node<E>,
    txn: &mut Option<Transaction<'node, E>>,
    rest: &str,
) -> Result<(), String> {
    let (coll, args) = split_collection_path(rest)?;
    let [id] = values::<1>(args)?;
    let deleted = with_txn(node, txn, |t| t.delete(&coll, &id))?;
    if deleted {
        println!("deleted");
    } else {
        not_found(&id);
    }
    Ok(())
}

fn find<'node, E: StorageEngine>(
    node: &'node Node<E>,
    txn: &mut Option<Transaction<'node, E>>,
    rest: &str,
) -> Result<(), String> {
    let (coll, args) = split_collection_path(rest)?;
    let filter = if args.is_empty() {
        Document::new()
    } else {
        let [filter] = values::<1>(args)?;
        as_document(filter)?
    };
    let docs: Vec<_> = with_txn(node, txn, |t| t.find(&coll, &filter)?.collect())?;
    let found = docs.len();
    for doc in docs {
        println!("{}", to_json(Bson::Document(doc)));
    }
    println!("({found} found)");
    Ok(())
}

fn schema<'node, E: StorageEngine>(
    node: &'node Node<E>,
    txn: &mut Option<Transaction<'node, E>>,
    rest: &str,
) -> Result<(), String> {
    let coll = collection_path(rest)?;
    for (path, field) in with_txn(node, txn, |t| t.collection_schema(&coll))? {
        let strict = if field.strict { " strict" } else { "" };
        println!("{path}: {}{strict}", field.field_type);
    }
    Ok(())
}

fn set_type<'node, E: StorageEngine>(
    node: &'node Node<E>,
    txn: &mut Option<Transaction<'node, E>>,
    rest: &str,
) -> Result<(), String> {
    let (coll, args) = split_collection_path(rest)?;
    let (path, field_type, strict) = match words(args)[..] {
        [path, ty] => (path, ty, false),
        [path, ty, "strict"] => (path, ty, true),
        _ => return Err("usage: set-type <ns>.<coll> <path> <type> [strict]".into()),
    };
    let field_type: FieldType = field_type.parse().map_err(message)?;
    let field = FieldSchema { field_type, strict };
    let path = field_path(path)?;
    with_txn(node, txn, |t| t.set_field_type(&coll, &path, field))
}

fn unset_type<'node, E: StorageEngine>(
    node: &'node Node<E>,
    txn: &mut Option<Transaction<'node, E>>,
    rest: &str,
) -> Result<(), String> {
    let (coll, args) = split_collection_path(rest)?;
    let [path] = words(args)[..] else {
        return Err("usage: unset-type <ns>.<coll> <path>".into());
    };
    let path = field_path(path)?;
    with_txn(node, txn, |t| t.remove_field_type(&coll, &path))
}

fn indexes<'node, E: StorageEngine>(
    node: &'node Node<E>,
    txn: &mut Option<Transaction<'node, E>>,
    rest: &str,
) -> Result<(), String> {
    let coll = collection_path(rest)?;
    for index in with_txn(node, txn, |t| t.list_indexes(&coll))? {
        let unique = if index.unique { " unique" } else { "" };
        let building = match index.state {
            IndexState::Building => " building",
            IndexState::Ready => "",
        };
        println!("{}{unique}{building}", index.path);
    }
    Ok(())
}

fn create_index<'node, E: StorageEngine>(
    node: &'node Node<E>,
    txn: &mut Option<Transaction<'node, E>>,
    rest: &str,
) -> Result<(), String> {
    let (coll, args) = split_collection_path(rest)?;
    let (path, unique) = match words(args)[..] {
        [path] => (path, false),
        [path, "unique"] => (path, true),
        _ => return Err("usage: create-index <ns>.<coll> <path> [unique]".into()),
    };
    let path = field_path(path)?;
    match txn {
        Some(open) => open.create_index_on_empty(&coll, &path, unique),
        // Builds from existing Documents, committing on its own.
        None => node.create_index(&coll, &path, unique),
    }
    .map_err(message)
}

fn drop_index<'node, E: StorageEngine>(
    node: &'node Node<E>,
    txn: &mut Option<Transaction<'node, E>>,
    rest: &str,
) -> Result<(), String> {
    let (coll, args) = split_collection_path(rest)?;
    let [path] = words(args)[..] else {
        return Err("usage: drop-index <ns>.<coll> <path>".into());
    };
    let path = field_path(path)?;
    with_txn(node, txn, |t| t.drop_index(&coll, &path))
}

/// Run `work` in the open transaction, or in its own autocommit transaction
/// if none is open.
fn with_txn<'node, E: StorageEngine, T>(
    node: &'node Node<E>,
    txn: &mut Option<Transaction<'node, E>>,
    work: impl FnOnce(&mut Transaction<'_, E>) -> psdb_core::Result<T>,
) -> Result<T, String> {
    match txn {
        Some(open) => work(open),
        None => node.run(work),
    }
    .map_err(message)
}

/// The error as a message to print. Exits instead if the Node can no
/// longer commit, so a script fed to `psdb` stops with a non-zero status.
#[expect(
    clippy::needless_pass_by_value,
    reason = "used as `map_err(message)`, which hands over the error"
)]
fn message(e: psdb_core::Error) -> String {
    if e.requires_reopen() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
    e.to_string()
}

fn collection_path(text: &str) -> Result<CollectionPath, String> {
    text.parse().map_err(message)
}

fn field_path(text: &str) -> Result<FieldPath, String> {
    text.parse().map_err(message)
}

/// Split `<ns>.<coll> rest...` into the Collection path and the rest.
fn split_collection_path(text: &str) -> Result<(CollectionPath, &str), String> {
    let (path, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    Ok((collection_path(path)?, rest.trim()))
}

fn words(text: &str) -> Vec<&str> {
    text.split_whitespace().collect()
}

/// Parse exactly `N` whitespace-separated Extended JSON values.
fn values<const N: usize>(text: &str) -> Result<[Bson; N], String> {
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    let mut parsed = Vec::new();
    loop {
        // Where the next argument starts, for pointing at it in errors.
        let start = stream.byte_offset();
        let Some(next) = stream.next() else { break };
        let argument = parsed.len() + 1;
        let json = next.map_err(|e| {
            let token = text[start..].split_whitespace().next().unwrap_or("");
            format!(
                "argument {argument} is not valid JSON ({e}) at `{token}`\n\
                 hint: quote strings (\"abc\"); write UUIDs as {{\"$uuid\": \"0192f3a8-...\"}}"
            )
        })?;
        too_large_integers(&json).map_err(|e| format!("argument {argument}: {e}"))?;
        let value = Bson::try_from(json)
            .map_err(|e| format!("argument {argument} is not valid Extended JSON: {e}"))?;
        parsed.push(value);
    }
    let count = parsed.len();
    parsed
        .try_into()
        .map_err(|_| format!("expected {N} JSON value(s), got {count}"))
}

/// Refuse integers outside the `i64` range, which BSON would silently store
/// as rounded doubles. Needs `serde_json`'s `arbitrary_precision`: without
/// it, integers beyond `u64` already arrive as doubles.
fn too_large_integers(json: &Value) -> Result<(), String> {
    match json {
        // An integer literal is never `is_f64`, however large.
        Value::Number(n) if !n.is_i64() && !n.is_f64() => Err(format!(
            "{n} does not fit a 64-bit integer; write {n}.0 to store it as a rounded double"
        )),
        Value::Array(items) => items.iter().try_for_each(too_large_integers),
        Value::Object(fields) => fields.values().try_for_each(too_large_integers),
        _ => Ok(()),
    }
}

fn as_document(value: Bson) -> Result<Document, String> {
    match value {
        Bson::Document(doc) => Ok(doc),
        other => Err(format!("expected a JSON object, got {other}")),
    }
}

fn to_json(value: Bson) -> String {
    to_json_value(value).to_string()
}

/// Relaxed Extended JSON, except UUIDs print as `{"$uuid": "..."}`, the
/// same form the shell accepts, rather than as base64 `$binary`.
fn to_json_value(value: Bson) -> Value {
    match value {
        Bson::Binary(Binary {
            subtype: BinarySubtype::Uuid,
            bytes,
        }) if bytes.len() == 16 => {
            json!({ "$uuid": Uuid::from_slice(&bytes).expect("16 bytes").to_string() })
        }
        Bson::Document(doc) => Value::Object(
            doc.into_iter()
                .map(|(k, v)| (k, to_json_value(v)))
                .collect(),
        ),
        Bson::Array(items) => Value::Array(items.into_iter().map(to_json_value).collect()),
        other => other.into_relaxed_extjson(),
    }
}

/// Report a missing Document, with a hint when the `_id` looks like a UUID
/// typed as a plain string.
fn not_found(id: &Bson) {
    println!("not found");
    if let Bson::String(text) = id
        && Uuid::try_parse(text).is_ok()
    {
        println!("hint: {text:?} is a string; for a UUID write {{\"$uuid\": \"{text}\"}}");
    }
}

fn print_names(names: &[String]) {
    for name in names {
        println!("{name}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(text: &str) -> Result<Bson, String> {
        values::<1>(text).map(|[value]| value)
    }

    #[test]
    fn integers_that_fit_stay_integers() {
        assert_eq!(one("42").unwrap(), Bson::Int32(42));
        assert_eq!(one("9223372036854775807").unwrap(), Bson::Int64(i64::MAX));
        assert_eq!(one("-9223372036854775808").unwrap(), Bson::Int64(i64::MIN));
    }

    #[test]
    fn integers_too_large_for_64_bits_are_refused() {
        for text in [
            "9223372036854775808",
            "18446744073709551616",
            "100000000000000000000",
            "-9223372036854775809",
            r#"{"a": [1, 100000000000000000000]}"#,
        ] {
            let err = one(text).unwrap_err();
            assert!(
                err.contains("does not fit a 64-bit integer"),
                "{text}: {err}"
            );
        }
    }

    #[test]
    fn doubles_stay_doubles() {
        assert_eq!(one("1.5").unwrap(), Bson::Double(1.5));
        assert_eq!(one("1e3").unwrap(), Bson::Double(1000.0));
        assert_eq!(one("100000000000000000000.0").unwrap(), Bson::Double(1e20));
        assert_eq!(one("-0.0").unwrap(), Bson::Double(-0.0));
    }

    #[test]
    fn extended_json_still_parses() {
        assert_eq!(one(r#"{"$numberLong": "5"}"#).unwrap(), Bson::Int64(5));
        assert_eq!(
            one(r#"{"$numberDouble": "2.5"}"#).unwrap(),
            Bson::Double(2.5)
        );
        assert_eq!(
            one(r#"{"$date": "2024-01-02T03:04:05Z"}"#).unwrap(),
            Bson::DateTime(bson::DateTime::from_millis(1_704_164_645_000))
        );
        assert_eq!(
            one(r#"{"a": {"b": [1, 2.5, "x", null, true]}}"#).unwrap(),
            Bson::Document(bson::doc! { "a": { "b": [1, 2.5, "x", null, true] } })
        );
    }

    #[test]
    fn numbers_print_as_relaxed_extended_json() {
        assert_eq!(to_json(Bson::Int32(42)), "42");
        assert_eq!(to_json(Bson::Int64(i64::MAX)), "9223372036854775807");
        assert_eq!(to_json(Bson::Double(1.5)), "1.5");
        assert_eq!(to_json(Bson::Double(1e20)), "1e+20");
    }
}
