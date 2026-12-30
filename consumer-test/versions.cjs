// Read and commit versions (minigraf#1031). Run by test/versions.test.mjs and
// by the installed-package contract.
const assert = require('node:assert/strict')
const path = require('node:path')

const NUMBERS = '(query [:find ?n :where [?e :n ?n]])'
const coded = (code) => (e) => e.message.startsWith(`[${code}]`)

exports.versionsContract = function ({ MiniGrafDb, LogWriter }, dir) {
  const db = MiniGrafDb.inMemory()
  const empty = db.query(NUMBERS)
  assert.equal(empty.snapshotVersion(), 0n)
  assert.equal(empty.nextBatch(1), null)
  assert.equal(empty.snapshotVersion(), 0n, 'after the end')

  db.execute('(transact [[:a :n 1]])')
  db.execute('(transact [[:b :n 2]])')
  const cursors = [
    db.query(NUMBERS),
    db.prepare(NUMBERS).query(),
    db.query('(query [:find ?n :as-of 1 :where [?e :n ?n]])')
  ]
  const tx = db.beginWrite()
  tx.execute('(transact [[:c :n 3]])')
  const version = tx.commitWithVersion()
  assert.equal(version, 3n)
  assert.equal(tx.isOpen, false)
  assert.throws(() => tx.commitWithVersion(), coded('API-018'))
  for (const cursor of cursors) {
    assert.equal(cursor.snapshotVersion(), 2n, 'before a batch')
    assert.notEqual(cursor.nextBatch(1), null)
    assert.equal(cursor.snapshotVersion(), 2n, 'between batches')
    while (cursor.nextBatch(1) !== null);
    assert.equal(cursor.snapshotVersion(), 2n, 'after the end')
    assert.ok(cursor.snapshotVersion() < version)
    cursor.close()
    assert.throws(() => cursor.snapshotVersion(), coded('API-018'))
  }

  const nothing = db.beginWrite()
  nothing.execute(NUMBERS)
  assert.equal(nothing.commitWithVersion(), null)
  const plain = db.beginWrite()
  plain.execute('(retract [[:absent :n 9]])')
  assert.equal(plain.commit(), undefined)

  const after = db.query(NUMBERS)
  assert.equal([...after].length, 3)
  assert.equal(after.snapshotVersion(), 4n, 'an iterated cursor keeps its version')

  let own
  const messages = []
  const attempt = (f) => { try { f(); messages.push('no error') } catch (e) { messages.push(e.message) } }
  db.registerPredicate('versions?', () => {
    attempt(() => own.snapshotVersion())
    return true
  })
  own = db.query('(query [:find ?n :where [?e :n ?n] [(versions? ?n)]])')
  assert.notEqual(own.nextBatch(10), null)
  assert.deepEqual(messages, Array(3).fill('the cursor is already reading a batch'))
  assert.equal(own.snapshotVersion(), 4n)

  let running
  messages.length = 0
  db.registerPredicate('commits?', () => {
    attempt(() => running.commitWithVersion())
    return true
  })
  running = db.beginWrite()
  running.execute('(transact [[:d :n 4]])')
  running.execute('(query [:find ?n :where [:d :n ?n] [(commits? ?n)]])')
  assert.equal(messages.length, 1)
  assert.ok(messages[0].startsWith('[INT-001]'))
  assert.equal(running.commitWithVersion(), 5n)

  const reading = db.query(NUMBERS)
  const ended = db.query(NUMBERS)
  assert.equal([...ended].length, 4)
  db.close()
  for (const cursor of [reading, ended]) {
    assert.throws(() => cursor.snapshotVersion(), coded('API-018'))
  }

  const file = path.join(dir, 'versions.graph')
  const last = 2n ** 64n - 2n
  const writer = LogWriter.create(file)
  writer.append({
    entity: '82958a33-8334-5ef8-ae38-de39ce3fab69',
    attribute: ':n',
    value: { type: 'integer', value: 1n },
    txCount: last,
    txId: 1n,
    validFrom: 0n,
    validTo: 9223372036854775807n,
    asserted: true
  })
  writer.finish()
  const big = new MiniGrafDb(file)
  assert.equal(big.query(NUMBERS).snapshotVersion(), last)
  const newest = big.beginWrite()
  newest.execute('(transact [[:b :n 2]])')
  assert.equal(newest.commitWithVersion(), last + 1n)
  big.close()
}
