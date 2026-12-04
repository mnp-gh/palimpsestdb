# psdb-cli

`psdb`: an interactive shell over an embedded PalimpsestDB. Values are MongoDB relaxed Extended JSON. With `--data-dir <path>`, every commit is durable in that directory: a WAL in `wal` and a `fjall` Storage Engine in `engine`. Without it, all data is lost on exit.

```
$ cargo run -p psdb-cli -- --data-dir ./data
psdb> create-ns shop
psdb> create-coll shop.orders
psdb> insert shop.orders {"_id": 1, "item": "book", "qty": 2}
psdb> set-type shop.orders qty int
psdb> create-index shop.orders qty
psdb> find shop.orders {"qty": {"$gt": 1}}
psdb> begin
psdb(txn)> delete shop.orders 1
psdb(txn)> abort
```

Type `help` for every command.

Commands piped in on stdin run as a script: the first error stops it with exit status 1, so an open Transaction is never committed. A script that ends with a Transaction still open also exits with status 1, and the Transaction is aborted.

Only one `psdb` (or other Node) can have a `--data-dir` open at a time; a second one fails to start.

**Depends on:** `psdb-core`, `psdb-storage`, `psdb-storage-fjall`, `psdb-storage-memory`. This is where the Storage Engine is chosen: `fjall` with `--data-dir`, `MemoryEngine` without.
