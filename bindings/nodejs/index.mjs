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

const DT_TYPE_JSONB = 6;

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
  constructor(dbPath, options = {}) {
    const keyHex = options.encryptionKeyHex ?? null;
    this._handle = native.open(String(dbPath), keyHex);
  }

  version() {
    return native.version();
  }

  exec(sql) {
    return native.exec(this._handle, sql);
  }

  /**
   * Integers beyond Number.MAX_SAFE_INTEGER are given as BigInt, NUMERIC as text, and TIMESTAMP and
   * TIMESTAMPTZ as seconds since 1970 with their fraction.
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
    // Auto-parse JSONB columns directly into JS objects/arrays!
    const rows = raw.rows.map((row) =>
      row.map((val, idx) => {
        if (val !== null && raw.types[idx] === DT_TYPE_JSONB && typeof val === "string") {
          try {
            return JSON.parse(val);
          } catch {
            return val;
          }
        }
        return val;
      })
    );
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
