export type SqlValue = null | number | bigint | string | Uint8Array;

export type Sql = {
  exec(sql: string): Promise<void>;
  run(sql: string, ...params: SqlValue[]): Promise<void>;
  get<T extends object>(sql: string, ...params: SqlValue[]): Promise<T | undefined>;
  all<T extends object>(sql: string, ...params: SqlValue[]): Promise<T[]>;
};

export type Database = Sql & { transaction<T>(change: (tx: Sql) => Promise<T>): Promise<T> };
