const assert = require('node:assert/strict')
const path = require('node:path')

const UPDATE = `(update [:where [?e :task/status :draft]
  :retract [[?e $attr :draft]] :assert [[?e $attr $status]]
  :max-work $work :max-writes $writes])`
const QUERY = '(query [:find ?s :where [?e :task/status ?s] :order-by [?s]])'
const bindings = {
  attr: { type: 'keyword', value: ':task/status' },
  status: { type: 'keyword', value: ':ready' },
  work: 1000,
  writes: 6
}
const rows = json => JSON.parse(json).results
const code = (fn, expected) => assert.throws(fn, e => e.message.startsWith(`[${expected}]`))

function updateContract (MiniGrafDb, dir) {
  const file = path.join(dir, 'update.graph')
  const db = new MiniGrafDb(file)
  code(() => db.execute(UPDATE), 'API-028')
  code(() => db.prepare(UPDATE), 'API-028')
  code(() => db.query(UPDATE), 'API-012')
  let tx
  let calls = 0
  const target = '82958a33-8334-5ef8-ae38-de39ce3fab69'
  db.registerPredicate('update-reentry?', () => {
    calls++
    code(() => tx.execute('invalid'), 'INT-001')
    code(() => tx.executeWith('invalid', { bad: [] }), 'INT-001')
    code(() => tx.incomingRefs(target, 1, 100), 'INT-001')
    code(() => tx.commit(), 'INT-001')
    code(() => tx.rollback(), 'INT-001')
    return true
  })
  tx = db.beginWrite({ chunkFacts: 4 })
  tx.execute('(transact [[:a :task/status :draft] [:b :task/status :draft] [:c :task/status :draft]])')
  assert.equal(tx.execute('(update [:where [?e :task/status :draft] :assert [[?e :seen true]] :max-work 1000 :max-writes 3])'), '{"ok":true}')
  const before = [[':draft'], [':draft'], [':draft']]
  for (const [bad, expected] of [
    [{ work: 0 }, 'QRY-016'], [{ writes: 1 }, 'QRY-017'],
    [{ writes: { type: 'integer', value: 1n } }, 'QRY-017'],
    [{ work: -1 }, 'PRS-115'], [{ attr: ':task/status' }, 'API-024'],
    [{ work: { type: 'float', value: 1 } }, 'API-024']
  ]) {
    code(() => tx.executeWith(UPDATE, { ...bindings, ...bad }), expected)
    assert.deepEqual(rows(tx.execute(QUERY)), before)
  }
  code(() => tx.executeWith(UPDATE), 'API-022')
  code(() => tx.executeWith(UPDATE, null), 'API-022')
  code(() => tx.execute(UPDATE), 'API-010')
  for (const command of ['(transact [[:x :v 1]])', '(retract [[:a :task/status :draft]])', '(rule [(r ?e) [?e :task/status :draft]])']) {
    code(() => tx.executeWith(command), 'API-029')
  }
  for (const [statement, expected] of [
    ['(update [:where [?e :task/status ?s] :assert [[?e :x 1]] :retract [[?e :x 1]] :max-work 1000 :max-writes 0])', 'QRY-018'],
    ['(update [:where [?e :task/status ?s] :assert [[?e ?e 1]] :max-work 1000 :max-writes 10])', 'QRY-020'],
    ['(update [:where [?e :task/status ?s] [(update-reentry? ?s)] :assert [[?e :x 1]] :max-work 1000 :max-writes 10])', 'QRY-019']
  ]) {
    code(() => tx.executeWith(statement), expected)
    assert.deepEqual(rows(tx.execute(QUERY)), before)
  }
  assert.equal(calls, 0)
  assert.equal(tx.executeWith(UPDATE, bindings), '{"ok":true}')
  assert.deepEqual(rows(tx.executeWith('(query [:find ?s :where [?e :task/status $status] [?e :task/status ?s] [(keyword? ?s)]])', bindings)), [[':ready'], [':ready'], [':ready']])
  assert.deepEqual(rows(tx.executeWith(QUERY, null)), [[':ready'], [':ready'], [':ready']])
  for (const value of [[], {}, undefined, Symbol('bad'), () => 1]) {
    assert.throws(() => tx.executeWith(QUERY, { unused: value }), TypeError)
  }
  code(() => tx.executeWith(QUERY, { unused: new Set([new Set([1])]) }), 'API-021')
  assert.deepEqual(rows(tx.executeWith(QUERY, Object.freeze({ unused: new Set([1]) }))), [[':ready'], [':ready'], [':ready']])
  assert.throws(() => tx.executeWith(QUERY, []), TypeError)
  code(() => tx.executeWith(QUERY, new Proxy({}, { ownKeys () { tx.execute('invalid') } })), 'INT-001')
  const getters = { get status () { return tx.executeWith('invalid', { bad: [] }) } }
  code(() => tx.executeWith(QUERY, getters), 'INT-001')
  assert.throws(() => tx.executeWith(QUERY, { get status () { throw new Error('getter failed') } }), /getter failed/)
  const reentry = '(query [:find ?s :where [:a :task/status ?s] [(update-reentry? ?s)]])'
  assert.deepEqual(rows(tx.execute(reentry)), [[':ready']])
  assert.deepEqual(rows(tx.executeWith(reentry)), [[':ready']])
  assert.equal(calls, 2)
  const data = '" ]) (transact [[:injected :x 1]])'
  tx.executeWith('(update [:where [:a :task/status ?s] :assert [[:a :payload $text] [:a :ref $ref] [:a :set $set]] :max-work 1000 :max-writes 3])', {
    text: data, ref: { type: 'ref', value: target }, set: new Set([1, 'x'])
  })
  assert.deepEqual(rows(tx.executeWith('(query [:find ?v :where [:a :payload $text] [:a :payload ?v]])', { text: data })), [[data]])
  assert.deepEqual(rows(tx.execute('(query [:find ?r :where [:a :ref ?r] [(ref? ?r)]])')), [[target]])
  assert.deepEqual(rows(tx.execute('(query [:find ?s :where [:a :set ?s]])')), [[['x', 1]]])
  tx.commit()
  code(() => tx.executeWith('invalid', { get bad () { throw new Error('conversion after finish') } }), 'API-018')
  code(() => tx.executeWith('invalid', { bad: [] }), 'API-018')
  code(() => tx.execute('invalid'), 'API-018')
  db.close()
  const reopened = new MiniGrafDb(file)
  assert.deepEqual(rows(reopened.execute(QUERY)), [[':ready'], [':ready'], [':ready']])
  const rb = reopened.beginWrite()
  rb.executeWith('(update [:where [?e :task/status :ready] :retract [[?e :task/status :ready]] :max-work 1000 :max-writes 3])')
  assert.deepEqual(rows(rb.execute(QUERY)), [])
  rb.rollback()
  code(() => rb.executeWith('invalid', { bad: [] }), 'API-018')
  assert.deepEqual(rows(reopened.execute(QUERY)), [[':ready'], [':ready'], [':ready']])
  const closed = reopened.beginWrite()
  reopened.close()
  code(() => closed.executeWith('invalid', { bad: [] }), 'API-018')
  code(() => closed.execute('invalid'), 'API-018')
}

module.exports = { updateContract }
