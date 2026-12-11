// A stand-in for the D1 binding, backed by Node's own SQLite and the real
// migration files, so the Worker's SQL runs for real in tests.
import { DatabaseSync } from "node:sqlite";
import { readdirSync, readFileSync } from "node:fs";

type Value = string | number | null;

class Statement {
  db: DatabaseSync;
  sql: string;
  args: Value[];

  constructor(db: DatabaseSync, sql: string, args: Value[] = []) {
    this.db = db;
    this.sql = sql;
    this.args = args;
  }

  bind(...args: Value[]): Statement {
    return new Statement(this.db, this.sql, args);
  }

  async first<T = Record<string, Value>>(): Promise<T | null> {
    return (this.db.prepare(this.sql).get(...this.args) as T | undefined) ?? null;
  }

  async all<T = Record<string, Value>>(): Promise<{ results: T[] }> {
    return { results: this.db.prepare(this.sql).all(...this.args) as T[] };
  }

  async run(): Promise<{ meta: { changes: number; last_row_id: number } }> {
    const done = this.db.prepare(this.sql).run(...this.args);
    return { meta: { changes: Number(done.changes), last_row_id: Number(done.lastInsertRowid) } };
  }
}

export function memoryDb() {
  const db = new DatabaseSync(":memory:");
  const dir = new URL("../migrations/", import.meta.url);
  for (const file of readdirSync(dir).sort()) {
    db.exec(readFileSync(new URL(file, dir), "utf8"));
  }
  return {
    prepare: (sql: string) => new Statement(db, sql),
    raw: db,
  };
}
