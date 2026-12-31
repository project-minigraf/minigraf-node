// The consumer contract every binding checks (spec §4), through CommonJS
// require: in memory, file-backed across a reopen, and the error for invalid
// Datalog. Usage: node contract.cjs <empty directory>
const assert = require('node:assert/strict')
const path = require('node:path')
const { MiniGrafDb, OVERRIDABLE_DEFAULTS } = require('minigraf')

const QUERY = '(query [:find ?n :where [?e :name ?n]])'
const names = (json) => JSON.parse(json).results.map((row) => row[0])

const mem = MiniGrafDb.inMemory()
mem.execute('(transact [[:alice :name "Alice"]])')
assert.deepEqual(names(mem.execute(QUERY)), ['Alice'])
console.log('ok: in memory')

mem.execute('(transact [[:bob :name "Bob"]])')
const pq = mem.prepare('(query [:find ?n :where [?e :name $name] [?e :name ?n]])')
for (const name of ['Alice', 'Bob']) assert.deepEqual(names(pq.execute({ name })), [name])
assert.deepEqual(names(pq.execute({ name: { type: 'string', value: 'Alice' } })), ['Alice'])
console.log('ok: prepared query runs with plain and typed bind values')

mem.execute('(transact [[:alice :tags #{1 "x"}]])')
const tags = JSON.parse(mem.execute('(query [:find ?t :where [?e :tags ?t]])')).results
assert.deepEqual(tags, [[['x', 1]]], 'a set value comes back as an array')
const member = mem.prepare('(query [:find ?t :where [?e :tags ?t] [(in? 1 $s)]])')
assert.deepEqual(JSON.parse(member.execute({ s: new Set([1, 2]) })).results, [[['x', 1]]], 'a set binds')
console.log('ok: set values come back and bind')

mem.execute('(transact [[:alice :age 30] [:bob :age 12]])')
mem.registerPredicate('adult?', (v) => v.type === 'integer' && v.value >= 18n)
assert.deepEqual(names(mem.execute('(query [:find ?n :where [?e :age ?a] [(adult? ?a)] [?e :name ?n]])')), ['Alice'])
mem.registerAggregate('product', { init: () => 1n, step: (acc, v) => acc * v.value, finish: (acc) => acc })
assert.deepEqual(JSON.parse(mem.execute('(query [:find (product ?a) :where [?e :age ?a]])')).results, [[360]])
mem.registerPredicate('boom?', () => { throw new Error('no') })
assert.throws(() => mem.execute('(query [:find ?a :where [?e :age ?a] [(boom? ?a)]])'),
  (e) => e.message === '[QRY-014] user function `boom?` failed: no')
console.log('ok: user functions run, and a throw is QRY-014')

assert.throws(() => mem.execute('(query [:find'), (e) => e instanceof Error && e.message.length > 0)
console.log('ok: invalid Datalog throws')

const file = path.join(process.argv[2], 'test.graph')
const db = new MiniGrafDb(file)
db.execute('(transact [[:bob :name "Bob"]])')
db.checkpoint()
db.close()
const again = new MiniGrafDb(file)
assert.deepEqual(names(again.execute(QUERY)), ['Bob'])
again.close()
console.log('ok: file-backed survives reopen')

// minigraf#872: the override list, the new open options and a prepared setter.
assert.deepEqual([...OVERRIDABLE_DEFAULTS], ['maxDerivedFacts', 'maxResults', 'maxIterations'])
const limited = MiniGrafDb.openWithOptions(path.join(process.argv[2], 'overrides.graph'), {
  allowOverrides: [],
  transactionChunkFacts: 2,
  maxIterations: 1000,
})
limited.execute('(transact [[:a :edge :b] [:b :edge :c] [:c :edge :d]])')
limited.execute('(rule [(reach ?x ?y) [?x :edge ?y]])')
limited.execute('(rule [(reach ?x ?y) [?x :edge ?z] (reach ?z ?y)])')
assert.throws(() => limited.execute('(query [:find ?x ?y :where (reach ?x ?y) :max-derived-facts 10])'),
  (e) => e.message.startsWith('[API-025]'))
const reach = limited.prepare('(query [:find ?x ?y :where (reach ?x ?y)])')
const derived = reach.withMaxIterations(1)
assert.throws(() => derived.execute(), (e) => e.message.startsWith('[INT-020]'))
assert.equal(JSON.parse(reach.execute()).results.length, 6, 'the receiver is unchanged')
limited.close()
assert.throws(() => derived.execute(), (e) => e.message.startsWith('[API-018]'))
console.log('ok: override list, open options and a prepared setter')


// minigraf#824: write transactions through the installed package.
const txFile = path.join(process.argv[2], 'tx.graph')
const txDb = new MiniGrafDb(txFile)
txDb.execute('(transact [[:alice :name "Alice"]])')
const tx = txDb.beginWrite({ chunkFacts: 1000 })
tx.execute('(transact [[:bob :name "Bob"]])')
assert.deepEqual(names(tx.execute(QUERY)).sort(), ['Alice', 'Bob'], 'the transaction reads its own write')
tx.commit()
const rolledBack = txDb.beginWrite()
try {
  rolledBack.execute('(transact [[:carol :name "Carol"]])')
  throw new Error('leave the block')
} catch (e) {
  assert.equal(e.message, 'leave the block')
} finally {
  rolledBack.rollback()
}
assert.deepEqual(names(txDb.execute(QUERY)).sort(), ['Alice', 'Bob'], 'the rollback discards')
assert.throws(() => tx.execute(QUERY), (e) => e.message.startsWith('[API-018]'), 'a finished transaction')
txDb.close()
const txAgain = new MiniGrafDb(txFile)
assert.deepEqual(names(txAgain.execute(QUERY)).sort(), ['Alice', 'Bob'], 'the commit survives reopen')
txAgain.close()
console.log('ok: write transactions commit, roll back and survive reopen')

// minigraf#925: incoming references through the installed package.
{
  const target = '82958a33-8334-5ef8-ae38-de39ce3fab69'
  const source = 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee'
  const file = path.join(process.argv[2], 'incoming.graph')
  const db = new MiniGrafDb(file)
  let tx
  let called = false
  db.registerPredicate('incoming-reentry?', () => {
    for (const args of [[target, 2, 100], ['invalid', -1, NaN], [{}, null, '1'], []]) {
      assert.throws(() => tx.incomingRefs(...args), e => e.message.startsWith('[INT-001]'))
    }
    called = true
    return true
  })
  tx = db.beginWrite()
  assert.deepEqual(tx.incomingRefs(target, 0, 0), { status: 'complete', links: [], recordsExamined: 0 })
  tx.execute(`(transact [[#uuid "${source}" :edge #uuid "${target}"]
    [#uuid "${source}" :other #uuid "${target}"] [:alias :edge :target] [:a :name "A"]])`)
  const complete = (transaction, attributes = [':edge', ':other']) => {
    const result = transaction.incomingRefs(target.toUpperCase(), 2, 100)
    assert.equal(result.status, 'complete')
    assert.equal(Object.getPrototypeOf(result), Object.prototype)
    assert.deepEqual(result.links.sort((a, b) => a.attribute.localeCompare(b.attribute)),
      attributes.map(attribute => ({ source, attribute })))
    assert.ok(Number.isSafeInteger(result.recordsExamined) && result.recordsExamined <= 100)
  }
  complete(tx)
  for (const [links, records, budget, recordsExamined] of [[1, 100, 'links', 2], [2, 1, 'records', 1]]) {
    const result = tx.incomingRefs(target, links, records)
    assert.deepEqual(result, { status: 'exhausted', budget, recordsExamined })
    assert.equal('links' in result, false)
  }
  complete(tx) // retry
  tx.execute('(query [:find ?n :where [?e :name ?n] [(incoming-reentry? ?n)]])')
  assert.equal(called, true)
  assert.throws(() => tx.incomingRefs(target, '2', 100), e => e.message.startsWith('[API-017]'))
  tx.commit()
  assert.throws(() => tx.incomingRefs('invalid', -1, NaN), e => e.message.startsWith('[API-018]'))
  db.close()
  const reopened = new MiniGrafDb(file)
  const staged = reopened.beginWrite()
  complete(staged)
  staged.execute(`(retract [[#uuid "${source}" :edge #uuid "${target}"]])`)
  complete(staged, [':other'])
  staged.rollback()
  assert.throws(() => staged.incomingRefs('invalid', -1, NaN), e => e.message.startsWith('[API-018]'))
  const restored = reopened.beginWrite()
  complete(restored)
  reopened.close()
  assert.throws(() => restored.incomingRefs({}, null, '1'), e => e.message.startsWith('[API-018]'))
  console.log('ok: incoming refs, exhaustion, retry, reentry, reopen and rollback')
}

require('./update.cjs').updateContract(MiniGrafDb, process.argv[2])
console.log('ok: bounded updates and typed execution')

require('./versions.cjs').versionsContract(require('minigraf'), process.argv[2])
console.log('ok: read and commit versions')
