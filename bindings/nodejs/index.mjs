/**
 * DovetailDB Node.js Binding (Zero npm dependencies — native Node-API addon over C-ABI).
 *
 * Usage:
 *   import { open } from './index.mjs';
 *   const db = open('app.dtdb');
 *   db.exec("CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT UNIQUE, meta JSONB)");
 *   db.query("INSERT INTO users (name, meta) VALUES ($1, $2)", ["Serkan", { role: "admin" }]);
 *   const res = db.query("SELECT id, name, meta FROM users WHERE meta @> $1", [{ role: "admin" }]);
 *   console.log(res.objects());
 *   db.close();
 */

import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const __dirname = path.dirname(fileURLToPath(import.meta.url));
const native = require(path.join(__dirname, "dovetail_node.node"));

/** What is made of a value of the library, by PostgreSQL's number for the type of its column. */
const parseJson = (text) => JSON.parse(text);
// The library gives seconds, whose fraction is not exact as a double. A Date has only milliseconds.
const toDate = (seconds) => (Number.isFinite(seconds) ? new Date(Math.floor(seconds * 1000 + 0.0005)) : seconds);
const READERS = new Map([
  [114, parseJson], // json
  [3802, parseJson], // jsonb
  [1114, toDate], // timestamp
  [1184, toDate], // timestamptz
]);

export class QueryResult {
  constructor(columns, rows, rowsAffected) {
    this.columns = columns;
    this.rows = rows;
    this.rowsAffected = rowsAffected;
  }

  /** Converts positional rows into plain JS objects keyed by column name. */
  objects() {
    return this.rows.map((r) => {
      const obj = {};
      for (let i = 0; i < this.columns.length; i++) {
        obj[this.columns[i]] = r[i];
      }
      return obj;
    });
  }
}

export class Database {
  /** Errors have the SQLSTATE of PostgreSQL in `code`, such as "23505" for a duplicate key. */
  constructor(dbPath, options = {}) {
    const keyHex = options.encryptionKeyHex ?? null;
    this._handle = native.open(String(dbPath), keyHex);
  }

  /**
   * Another connection to the same file, with transactions of its own. A file can be opened only once.
   * Every connection is closed by itself; the last one closes the file.
   */
  connect() {
    const other = Object.create(Database.prototype);
    other._handle = native.connect(this._handle);
    return other;
  }

  version() {
    return native.version();
  }

  exec(sql) {
    return native.exec(this._handle, sql);
  }

  /**
   * Integers beyond Number.MAX_SAFE_INTEGER are given as BigInt and NUMERIC as text. TIMESTAMPTZ and
   * TIMESTAMP, which is read as UTC, are a Date in milliseconds (`ts::text` has the microseconds), and
   * Infinity or -Infinity if they are that. DATE, TIME and INTERVAL are text.
   */
  query(sql, params = []) {
    const encodedParams = params.map((p) => {
      if (p instanceof Date) return p.toISOString();
      if (ArrayBuffer.isView(p) && !Buffer.isBuffer(p)) return Buffer.from(p.buffer, p.byteOffset, p.byteLength);
      // As text it can still become a NUMERIC.
      if (typeof p === "bigint" && BigInt.asIntN(64, p) !== p) return p.toString();
      if (
        p !== null &&
        p !== undefined &&
        typeof p === "object" &&
        !Buffer.isBuffer(p)
      ) {
        return JSON.stringify(p);
      }
      return p;
    });
    const raw = native.query(this._handle, sql, encodedParams);
    const readers = raw.types.map((oid) => READERS.get(oid));
    const rows = readers.some(Boolean)
      ? raw.rows.map((row) => row.map((val, i) => (val !== null && readers[i] ? readers[i](val) : val)))
      : raw.rows;
    return new QueryResult(raw.columns, rows, raw.rowsAffected);
  }

  begin() {
    native.begin(this._handle);
  }

  commit() {
    native.commit(this._handle);
  }

  rollback() {
    native.rollback(this._handle);
  }

  /**
   * Runs `fn(db)` in a transaction, commits when it returns and rolls back when it throws. After an error
   * in a transaction only its rollback is accepted, and a commit throws.
   */
  transaction(fn) {
    this.begin();
    try {
      const out = fn(this);
      this.commit();
      return out;
    } catch (err) {
      try {
        this.rollback();
      } catch {
        // ignore rollback error if already rolled back
      }
      throw err;
    }
  }

  checkpoint() {
    native.checkpoint(this._handle);
  }

  close() {
    if (this._handle) {
      native.close(this._handle);
      this._handle = null;
    }
  }
}

export function open(dbPath, options = {}) {
  return new Database(dbPath, options);
}
