import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { open } from "./index.mjs";

function cleanup(base) {
  for (const suffix of ["", ".dtwal", ".lock"]) {
    const p = base + suffix;
    if (fs.existsSync(p)) fs.unlinkSync(p);
  }
}

const dbPath = path.join(os.tmpdir(), `dovetail_node_test_${process.pid}.dtdb`);
const encPath = path.join(os.tmpdir(), `dovetail_node_enc_${process.pid}.dtdb`);
cleanup(dbPath);
cleanup(encPath);

// 1. Core SQL, JSONB GIN, LATERAL, CTEs, Buffer BLOB, Transactions
const db = open(dbPath);
console.log(`[Node.js] Connected to DovetailDB v${db.version()}`);

db.exec(`
  CREATE TABLE events (
    id SERIAL PRIMARY KEY,
    code TEXT UNIQUE,
    raw BLOB,
    meta JSONB
  )
`);
db.exec("CREATE INDEX idx_ev_gin ON events USING GIN (meta)");

const sampleBuf = Buffer.alloc(16384);
for (let i = 0; i < sampleBuf.length; i++) sampleBuf[i] = i & 0xff;

db.query("INSERT INTO events (code, raw, meta) VALUES ($1, $2, $3)", [
  "ev_01",
  sampleBuf,
  { env: "prod", tags: ["fast", "wal", "napi"] },
]);

// Rollback test
let threw = false;
try {
  db.transaction(() => {
    db.query("INSERT INTO events (code, meta) VALUES ($1, $2)", [
      "rolled_back",
      { env: "dev", tags: ["tmp"] },
    ]);
    throw new Error("intentional rollback");
  });
} catch {
  threw = true;
}
assert.equal(threw, true);

// After an error nothing of the transaction is kept, also if the program goes on.
const count = () => db.query("SELECT count(*) FROM events").rows[0][0];
const before = count();
db.begin();
db.query("INSERT INTO events (code) VALUES ($1)", ["lost_1"]);
assert.throws(() => db.query("INSERT INTO events (code) VALUES ($1)", ["ev_01"]));
assert.throws(() => db.query("INSERT INTO events (code) VALUES ($1)", ["lost_2"]), /aborted/);
assert.throws(() => db.commit(), /rolled back/);
assert.equal(count(), before);
assert.throws(
  () =>
    db.transaction(() => {
      db.query("INSERT INTO events (code) VALUES ($1)", ["lost_3"]);
      try {
        db.exec("SELECT * FROM missing");
      } catch {
        // The program overlooks it.
      }
    }),
  /rolled back/
);
assert.equal(count(), before);

// Commit test
db.transaction(() => {
  db.query("INSERT INTO events (code, meta) VALUES ($1, $2)", [
    "ev_02",
    { env: "prod", tags: ["jsonb"] },
  ]);
});

const joined = db.query(`
  WITH prod_events AS (
    SELECT id, code, meta FROM events WHERE meta @> '{"env":"prod"}'
  )
  SELECT p.code, t.value AS tag
  FROM prod_events p
  CROSS JOIN LATERAL jsonb_array_elements_text(p.meta -> 'tags') AS t
  ORDER BY p.code ASC, tag ASC
`);
assert.equal(joined.rows.length, 4);
assert.deepEqual(joined.objects()[0], { code: "ev_01", tag: "fast" });
assert.deepEqual(joined.objects()[3], { code: "ev_02", tag: "jsonb" });

const blobRes = db.query("SELECT raw, meta FROM events WHERE code = $1", ["ev_01"]);
assert.equal(Buffer.compare(blobRes.rows[0][0], sampleBuf), 0);
assert.equal(blobRes.rows[0][1].env, "prod");
console.log("  [Node.js] JSONB GIN + LATERAL + 16KB Buffer BLOB + Txn rollback/commit verified!");

// Values that a JavaScript number cannot hold, and parameters of other types
const one = (sql, params) => db.query(sql, params).rows[0];
assert.deepEqual(one("SELECT 9007199254740991::bigint, 9007199254740993::bigint, (-9223372036854775808)::bigint"), [
  9007199254740991, 9007199254740993n, -9223372036854775808n,
]);
assert.deepEqual(one("SELECT $1::bigint, $2::numeric, $3::bigint", [9007199254740993n, 2n ** 70n, 5n]), [
  9007199254740993n, "1180591620717411303424", 5,
]);
assert.deepEqual(one("SELECT $1::float8, $2::float8", [2 ** 63, -(2 ** 63)]), [2 ** 63, -(2 ** 63)]);
const now = new Date("2024-02-29T13:14:15.123Z");
assert.deepEqual(one("SELECT $1::timestamptz, TIMESTAMP '1969-12-31 23:59:59.75', 'infinity'::timestamp", [now]), [
  now, new Date("1969-12-31T23:59:59.750Z"), Infinity,
]);
for (const ms of [-62135596800000, 253402300799999]) assert.deepEqual(one("SELECT $1::timestamptz", [new Date(ms)]), [new Date(ms)]);
// Microseconds are cut off. For years far away they are too fine for a double.
for (const ms of [0, 1, 999, 1767225599999, -1, -2208988800000]) {
  assert.deepEqual(one("SELECT $1::timestamptz, $1::timestamptz + interval '999 microseconds'", [new Date(ms)]), [new Date(ms), new Date(ms)]);
}
assert.deepEqual(one("SELECT DATE '2026-12-29', TIME '10:20', NULL::timestamptz"), ["2026-12-29", "10:20:00", null]);
// The first value says nothing about the others.
assert.deepEqual(db.query("SELECT * FROM (VALUES (NULL::jsonb), ('{\"a\":1}'), ('null'), ('\"x\"')) v(j)").rows, [[null], [{ a: 1 }], [null], ["x"]]);
assert.deepEqual(db.query("SELECT 1 AS a, 2 AS b WHERE false").columns, ["a", "b"]);
assert.deepEqual(one("SELECT $1::bytea", [new Uint8Array([1, 0, 255])]), [Buffer.from([1, 0, 255])]);
console.log("  [Node.js] BigInt, Date and typed array values verified!");

// Errors have a code, and every connection has a transaction of its own.
const codeOf = (action) => {
  try {
    action();
  } catch (e) {
    return e.code;
  }
  assert.fail("no error");
};
assert.equal(codeOf(() => db.query("INSERT INTO events (code) VALUES ($1)", ["ev_01"])), "23505");
assert.equal(codeOf(() => db.query("SELECT * FROM missing")), "42P01");
assert.equal(codeOf(() => db.exec("SELEC 1")), "42601");
assert.throws(() => open(dbPath), (e) => e.code !== undefined && e.message.length > 0);
const second = db.connect();
db.begin();
db.exec("DELETE FROM events");
assert.equal(count(), 0);
assert.equal(second.query("SELECT count(*) FROM events").rows[0][0], 2);
db.rollback();
second.query("INSERT INTO events (code) VALUES ('second')");
second.close();
assert.throws(() => second.exec("SELECT 1"), /closed/);
assert.equal(count(), 3);
console.log("  [Node.js] Error codes and several connections verified!");

db.close();

// 2. ChaCha20-Poly1305 encrypted DB via native Node-API
const keyHex = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
const wrongHex = "00".repeat(32);

const edb = open(encPath, { encryptionKeyHex: keyHex });
edb.exec("CREATE TABLE vault (id SERIAL PRIMARY KEY, secret TEXT)");
edb.query("INSERT INTO vault (secret) VALUES ($1)", ["NODE_NAPI_SECRET_99"]);
edb.checkpoint();
edb.close();

assert.throws(() => open(encPath, { encryptionKeyHex: wrongHex }));

const edb2 = open(encPath, { encryptionKeyHex: keyHex });
const sres = edb2.query("SELECT secret FROM vault");
assert.equal(sres.rows[0][0], "NODE_NAPI_SECRET_99");
edb2.close();
console.log("  [Node.js] ChaCha20-Poly1305 encrypted DB verified!");

cleanup(dbPath);
cleanup(encPath);
console.log("Node.js native N-API binding test PASSED!");
