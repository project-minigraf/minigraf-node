// Write transactions (minigraf#824).
import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'
import { MiniGrafDb, WriteTransaction } from '../minigraf.js'

const NAMES = '(query [:find ?n :where [?e :person/name ?n]])'
const SETUP = '(transact [[:alice :person/name "Alice"] [:bob :person/name "Bob"]])'

const names = (json) => JSON.parse(json).results.map((r) => r[0]).sort()

function throwsCode (fn, code, what) {
  assert.throws(fn, (e) => e.message.startsWith(`[${code}]`), what ?? code)
}

function tmp () {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'minigraf-tx-'))
}

function memDb () {
  const db = MiniGrafDb.inMemory()
  db.execute(SETUP)
  return db
}

test('a transaction reads its own writes and commits', () => {
  const dir = tmp()
  const file = path.join(dir, 'g.graph')
  const db = new MiniGrafDb(file)
  db.execute(SETUP)
  assert.deepEqual(names(db.execute(NAMES)), ['Alice', 'Bob'], 'before the begin')
  const tx = db.beginWrite()
  assert.ok(tx instanceof WriteTransaction, 'WriteTransaction is exported')
  assert.deepEqual(JSON.parse(tx.execute('(transact [[:carol :person/name "Carol"]])')), { ok: true })
  assert.deepEqual(JSON.parse(tx.execute('(retract [[:bob :person/name "Bob"]])')), { ok: true })
  assert.deepEqual(names(tx.execute(NAMES)), ['Alice', 'Carol'])
  assert.equal(tx.isOpen, true)
  tx.commit()
  assert.equal(tx.isOpen, false)
  assert.deepEqual(names(db.execute(NAMES)), ['Alice', 'Carol'])
  db.close()
  const again = new MiniGrafDb(file)
  assert.deepEqual(names(again.execute(NAMES)), ['Alice', 'Carol'], 'after reopening')
  again.close()
  fs.rmSync(dir, { recursive: true, force: true })
})

test('a rollback leaves the database as it was', () => {
  const dir = tmp()
  const file = path.join(dir, 'g.graph')
  const db = new MiniGrafDb(file)
  db.execute(SETUP)
  const tx = db.beginWrite()
  tx.execute('(transact [[:carol :person/name "Carol"]])')
  tx.execute('(retract [[:bob :person/name "Bob"]])')
  tx.rollback()
  assert.deepEqual(names(db.execute(NAMES)), ['Alice', 'Bob'], 'after the rollback')
  db.close()
  const again = new MiniGrafDb(file)
  assert.deepEqual(names(again.execute(NAMES)), ['Alice', 'Bob'], 'after reopening')
  again.close()
  fs.rmSync(dir, { recursive: true, force: true })
})

test('try/finally rolls back when a statement throws', () => {
  const db = memDb()
  assert.throws(() => {
    const tx = db.beginWrite()
    try {
      tx.execute('(transact [[:dave :person/name "Dave"]])')
      throw new Error('boom')
    } finally {
      tx.rollback()
    }
  }, /boom/)
  assert.deepEqual(names(db.execute(NAMES)), ['Alice', 'Bob'])
  db.execute('(transact [[:erin :person/name "Erin"]])') // the lock is free
})

test('a failed statement stages nothing and leaves the transaction open', () => {
  const db = memDb()
  const tx = db.beginWrite()
  throwsCode(() => tx.execute('(transact [[:a'), 'PRS-004')
  throwsCode(() => tx.execute('(transact [[:x :p/v 1 {:valid-from "2020-01-01T00:00:00Z"}] [:x :p/v 1 {:valid-from "2021-01-01T00:00:00Z"}]])'), 'API-011')
  tx.execute('(transact [[:carol :person/name "Carol"]])')
  tx.commit()
  assert.deepEqual(names(db.execute(NAMES)), ['Alice', 'Bob', 'Carol'])
})

test('a finished transaction is API-018; rollback does nothing', () => {
  const db = memDb()
  const committed = db.beginWrite()
  committed.commit()
  const rolledBack = db.beginWrite()
  rolledBack.rollback()
  for (const tx of [committed, rolledBack]) {
    throwsCode(() => tx.execute(NAMES), 'API-018', 'execute')
    throwsCode(() => tx.commit(), 'API-018', 'commit')
    tx.rollback()
  }
})

test('every database call is INT-001 while a transaction is open', () => {
  const db = memDb()
  const pq = db.prepare(NAMES)
  const tx = db.beginWrite()
  const calls = {
    execute: () => db.execute(NAMES),
    query: () => db.query(NAMES),
    factLog: () => db.factLog(),
    prepare: () => db.prepare(NAMES),
    checkpoint: () => db.checkpoint(),
    beginWrite: () => db.beginWrite(),
    'prepared execute': () => pq.execute(),
    'prepared query': () => pq.query()
  }
  for (const [name, call] of Object.entries(calls)) throwsCode(call, 'INT-001', name)
  tx.rollback()
  for (const call of Object.values(calls)) {
    const r = call()
    if (r instanceof WriteTransaction) r.rollback()
  }
})

test('options: chunkFacts, synchronous and read-only', () => {
  const dir = tmp()
  const file = path.join(dir, 'g.graph')
  const db = new MiniGrafDb(file)
  throwsCode(() => db.beginWrite({ chunkFacts: -1 }), 'API-017', 'negative chunkFacts')
  throwsCode(() => db.beginWrite({ synchronous: 'sometimes' }), 'API-017', 'bad synchronous')
  const tx = db.beginWrite({ synchronous: 'normal', chunkFacts: 2 })
  for (let i = 0; i < 5; i++) tx.execute(`(transact [[:p${i} :person/name "P${i}"]])`)
  assert.equal(names(tx.execute(NAMES)).length, 5, 'a large transaction reads its writes')
  tx.commit()
  const full = db.beginWrite({ synchronous: 'full' })
  full.execute('(transact [[:q :person/name "Q"]])')
  full.commit()
  db.close()
  const again = new MiniGrafDb(file)
  assert.equal(names(again.execute(NAMES)).length, 6, 'every fact after reopening')
  again.close()
  const ro = MiniGrafDb.openWithOptions(file, { readOnly: true })
  throwsCode(() => ro.beginWrite(), 'API-014')
  ro.close()
  fs.rmSync(dir, { recursive: true, force: true })
})

test('close() rolls back an open transaction and finishes it', () => {
  const dir = tmp()
  const file = path.join(dir, 'g.graph')
  const db = new MiniGrafDb(file)
  db.execute(SETUP)
  const tx = db.beginWrite()
  tx.execute('(transact [[:carol :person/name "Carol"]])')
  db.close()
  throwsCode(() => tx.execute(NAMES), 'API-018', 'execute after close')
  throwsCode(() => tx.commit(), 'API-018', 'commit after close')
  tx.rollback()
  const again = new MiniGrafDb(file) // the file lock was released
  assert.deepEqual(names(again.execute(NAMES)), ['Alice', 'Bob'])
  again.close()
  fs.rmSync(dir, { recursive: true, force: true })
})

test('close() inside a transaction statement refuses without releasing resources', (t) => {
  const dir = tmp()
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const entry = fileURLToPath(new URL('../minigraf.js', import.meta.url))
  const child = spawnSync(process.execPath, ['-e', `
    const assert = require('node:assert/strict')
    const { MiniGrafDb } = require(${JSON.stringify(entry)})
    const file = ${JSON.stringify(path.join(dir, 'g.graph'))}
    const db = new MiniGrafDb(file)
    const query = '(query [:find ?n :where [?e :n ?n]])'
    db.execute('(transact [[:a :n 1]])')
    db.checkpoint()
    const cursor = db.query(query)
    const log = db.factLog()
    const prepared = db.prepare(query)
    let calls = 0
    db.registerPredicate('close?', () => {
      calls++
      assert.throws(() => db.close(), /\\[INT-001\\]/)
      return true
    })
    db.registerPredicate('uncaught-close?', () => { db.close(); return true })
    const tx = db.beginWrite()
    tx.execute('(transact [[:b :n 2]])')
    const result = tx.execute('(query [:find ?n :where [?e :n ?n] [(close? ?n)]])')
    assert.deepEqual(JSON.parse(result).results.sort((a, b) => a[0] - b[0]), [[1], [2]])
    assert.equal(calls, 2)
    assert.throws(() => tx.execute('(query [:find ?n :where [?e :n ?n] [(uncaught-close? ?n)]])'),
      e => e.message.startsWith('[QRY-014]') && e.message.includes('already in progress'))
    assert.equal(tx.isOpen, true)
    assert.deepEqual(JSON.parse(cursor.nextBatch(1)), [[1]])
    assert.deepEqual(log.nextBatch(1).map(r => r.value), [{ type: 'integer', value: 1n }])
    tx.commit()
    assert.deepEqual(JSON.parse(prepared.execute()).results.sort((a, b) => a[0] - b[0]), [[1], [2]])
    const rolledBack = db.beginWrite()
    rolledBack.execute('(transact [[:c :n 3]])')
    rolledBack.execute('(query [:find ?n :where [?e :n ?n] [(close? ?n)]])')
    db.close()
    assert.equal(rolledBack.isOpen, false)
    assert.throws(() => rolledBack.execute(query), /\\[API-018\\]/)
    assert.throws(() => rolledBack.commit(), /\\[API-018\\]/)
    rolledBack.rollback()
    assert.equal(cursor.nextBatch(1), null)
    assert.equal(log.nextBatch(1), null)
    assert.throws(() => prepared.execute(), /\\[API-018\\]/)
    const again = new MiniGrafDb(file)
    assert.deepEqual(JSON.parse(again.execute(query)).results.sort((a, b) => a[0] - b[0]), [[1], [2]])
    again.close()
  `], { timeout: 10000, encoding: 'utf8' })
  assert.ifError(child.error)
  assert.equal(child.status, 0, child.stderr)
})

test('a user function sees staged values; a call back into the database is QRY-014', () => {
  const db = memDb()
  db.registerPredicate('carol?', (v) => v.value === 'Carol')
  db.registerPredicate('calls-back?', () => { db.execute(NAMES); return true })
  let tx
  db.registerPredicate('calls-tx?', () => { tx.execute(NAMES); return true })
  tx = db.beginWrite()
  tx.execute('(transact [[:carol :person/name "Carol"]])')
  assert.deepEqual(names(tx.execute('(query [:find ?n :where [?e :person/name ?n] [(carol? ?n)]])')), ['Carol'])
  assert.throws(() => tx.execute('(query [:find ?n :where [?e :person/name ?n] [(calls-back? ?n)]])'),
    (e) => e.message.startsWith('[QRY-014]') && e.message.includes('already in progress'))
  assert.throws(() => tx.execute('(query [:find ?n :where [?e :person/name ?n] [(calls-tx? ?n)]])'),
    (e) => e.message.startsWith('[QRY-014]') && e.message.includes('already in progress'))
  tx.commit()
  assert.deepEqual(names(db.execute(NAMES)), ['Alice', 'Bob', 'Carol'])
})

test('rules registered inside a transaction stay after a rollback', () => {
  const db = memDb()
  const tx = db.beginWrite()
  tx.execute('(rule [(named ?e ?n) [?e :person/name ?n]])')
  tx.rollback()
  assert.deepEqual(names(db.execute('(query [:find ?n :where (named ?e ?n)])')), ['Alice', 'Bob'])
})

test('empty and query-only transactions take no transaction number', () => {
  const db = memDb()
  const before = db.currentTxCount()
  db.beginWrite().commit()
  const tx = db.beginWrite()
  tx.execute(NAMES)
  tx.commit()
  assert.equal(db.currentTxCount(), before)
})

const TARGET = '82958a33-8334-5ef8-ae38-de39ce3fab69' // UUID of :target
const SOURCE = 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee'
const incomingSetup = `(transact [[#uuid "${SOURCE.toUpperCase()}" :edge #uuid "${TARGET}"]
  [#uuid "${SOURCE}" :other #uuid "${TARGET}"] [:alias :edge :target]
  [:text :edge "${TARGET}"] [:set :edge #{#uuid "${TARGET}"}]])`
const incomingLinks = [':edge', ':other'].map(attribute => ({ source: SOURCE, attribute }))

function completeIncoming (tx, expected = incomingLinks) {
  const result = tx.incomingRefs(TARGET.toUpperCase(), 2, 100)
  assert.equal(Object.getPrototypeOf(result), Object.prototype)
  assert.deepEqual(Object.keys(result).sort(), ['links', 'recordsExamined', 'status'])
  assert.equal(result.status, 'complete')
  assert.deepEqual(result.links.sort((a, b) => a.attribute.localeCompare(b.attribute)), expected)
  assert.ok(Number.isSafeInteger(result.recordsExamined) && result.recordsExamined <= 100)
}

test('incomingRefs: exact caps, typed outcomes, scalar refs only and retry', () => {
  const db = MiniGrafDb.inMemory()
  const tx = db.beginWrite()
  assert.deepEqual(tx.incomingRefs(TARGET, -0, -0), { status: 'complete', links: [], recordsExamined: 0 })
  tx.execute(incomingSetup)
  completeIncoming(tx)
  for (const [links, records, budget, recordsExamined] of [[1, 100, 'links', 2], [2, 1, 'records', 1], [0, 0, 'records', 0]]) {
    const result = tx.incomingRefs(TARGET, links, records)
    assert.equal(Object.getPrototypeOf(result), Object.prototype)
    assert.deepEqual(result, { status: 'exhausted', budget, recordsExamined })
    assert.equal('links' in result, false)
  }
  assert.equal(tx.incomingRefs(TARGET, Number.MAX_SAFE_INTEGER, Number.MAX_SAFE_INTEGER).links.length, 2)
  completeIncoming(tx)
  tx.commit() // exhaustion did not discard staging
  const before = db.currentTxCount()
  const read = db.beginWrite()
  completeIncoming(read)
  read.commit()
  assert.equal(db.currentTxCount(), before, 'discovery takes no transaction number')
  db.close()
})

test('incomingRefs: strict arguments and lifecycle precedence', () => {
  const db = MiniGrafDb.inMemory()
  const tx = db.beginWrite()
  const invalid = [-1, 0.5, NaN, Infinity, -Infinity, Number.MAX_SAFE_INTEGER + 1,
    2 ** 64, '1', null, undefined, true, 1n, {}, [], new Number(1), Symbol('budget'),
    { valueOf () { throw new Error('must not coerce') } }]
  for (const value of invalid) {
    throwsCode(() => tx.incomingRefs(TARGET, value, 100), 'API-017')
    throwsCode(() => tx.incomingRefs(TARGET, 2, value), 'API-017')
  }
  for (const target of ['invalid', null, 1, {}, Symbol('target')]) {
    throwsCode(() => tx.incomingRefs(target, 2, 100), 'API-017')
  }
  throwsCode(() => tx.incomingRefs(TARGET), 'API-017', 'both budgets required')
  assert.equal(tx.isOpen, true)
  tx.execute(incomingSetup)
  completeIncoming(tx)
  tx.commit()
  const rolledBack = db.beginWrite()
  rolledBack.rollback()
  const closed = db.beginWrite()
  db.close()
  for (const finished of [tx, rolledBack, closed]) {
    throwsCode(() => finished.incomingRefs(TARGET, 2, 100), 'API-018')
    throwsCode(() => finished.incomingRefs('invalid', -1, NaN), 'API-018')
    throwsCode(() => finished.incomingRefs({}, Symbol('bad'), null), 'API-018')
    throwsCode(() => finished.incomingRefs(), 'API-018')
  }
})

test('incomingRefs: file commit, reopen, staged retraction and rollback', () => {
  const dir = tmp()
  const file = path.join(dir, 'incoming.graph')
  const db = new MiniGrafDb(file)
  const tx = db.beginWrite()
  tx.execute(incomingSetup)
  tx.commit()
  db.close()
  const again = new MiniGrafDb(file)
  const read = again.beginWrite()
  completeIncoming(read)
  read.execute(`(retract [[#uuid "${SOURCE}" :edge #uuid "${TARGET}"]])`)
  completeIncoming(read, incomingLinks.slice(1))
  read.rollback()
  const restored = again.beginWrite()
  completeIncoming(restored)
  restored.rollback()
  again.close()
  fs.rmSync(dir, { recursive: true, force: true })
})

test('incomingRefs: callback reentry precedes argument checks', () => {
  const db = MiniGrafDb.inMemory()
  let tx
  let seen = 0
  db.registerPredicate('incoming-reentry?', () => {
    throwsCode(() => tx.incomingRefs(TARGET, 2, 100), 'INT-001')
    throwsCode(() => tx.incomingRefs('invalid', -1, NaN), 'INT-001')
    throwsCode(() => tx.incomingRefs({}, Symbol('bad'), null), 'INT-001')
    throwsCode(() => tx.incomingRefs(), 'INT-001')
    seen++
    return true
  })
  tx = db.beginWrite()
  tx.execute('(transact [[:a :name "A"]])')
  tx.execute('(query [:find ?n :where [?e :name ?n] [(incoming-reentry? ?n)]])')
  assert.equal(seen, 1)
  tx.execute(incomingSetup)
  completeIncoming(tx)
  tx.commit()
  db.close()
})
