export * from './index'

/** Complete scalar Ref discovery, or exhaustion without partial links. */
export type IncomingRefs = import('./index').IncomingRefsComplete | import('./index').IncomingRefsExhausted

/** `validTo` of a fact that is valid forever. */
export declare const VALID_TIME_FOREVER: bigint

/** `walCheckpointThreshold` that never checkpoints, not even when the handle closes. */
export declare const WAL_CHECKPOINT_NEVER: number

/**
 * The override list that applies when `allowOverrides` is absent: the Rust
 * `Overridable::DEFAULTS`, read from the core library.
 */
export declare const OVERRIDABLE_DEFAULTS: ReadonlyArray<'maxDerivedFacts' | 'maxResults' | 'queryMemoryLimit' | 'maxIterations'>

declare module './index' {
  interface WriteTransaction {
    /** Run a query or bounded update; absent/null bindings mean no bindings. */
    executeWith(datalog: string, bindings?: Parameters<import('./index').PreparedQuery['execute']>[0] | null): string
  }
  interface Cursor {
    /** Rows of the answer (decoded like `execute()`'s `results`), read in batches. */
    [Symbol.iterator](): Iterator<unknown[]>
  }
  interface FactLog {
    /** Fact records, read in batches. */
    [Symbol.iterator](): Iterator<FactRecord>
  }
}
