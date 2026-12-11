import { MiniGrafDb } from 'minigraf'

const tx = MiniGrafDb.inMemory().beginWrite()
const result = tx.incomingRefs('82958a33-8334-5ef8-ae38-de39ce3fab69', 2, 100)
const examined: number = result.recordsExamined
if (result.status === 'complete') {
  const links: Array<{ source: string; attribute: string }> = result.links
  // @ts-expect-error Complete has no exhausted budget.
  result.budget
  void links
} else {
  const budget: 'links' | 'records' = result.budget
  // @ts-expect-error Exhausted must never expose partial links.
  result.links
  void budget
}
// @ts-expect-error Both budgets are mandatory.
tx.incomingRefs('82958a33-8334-5ef8-ae38-de39ce3fab69', 2)
// @ts-expect-error No string coercion for budgets.
tx.incomingRefs('82958a33-8334-5ef8-ae38-de39ce3fab69', '2', 100)
void examined

const bindings: NonNullable<Parameters<import('minigraf').PreparedQuery['execute']>[0]> = {
  attr: { type: 'keyword', value: ':task/status' },
  status: { type: 'keyword', value: ':ready' },
  work: 1000,
  writes: { type: 'integer', value: 6n }
}
const json: string = tx.executeWith(`(update [:where [?e :task/status :draft]
  :retract [[?e $attr :draft]] :assert [[?e $attr $status]]
  :max-work $work :max-writes $writes])`, bindings)
tx.executeWith('(query [:find ?s :where [?e :task/status ?s]])')
tx.executeWith('(query [:find ?s :where [?e :task/status ?s]])', null)
// @ts-expect-error Bind values cannot be functions.
tx.executeWith('(query [:find ?s :where [?e :task/status $s]])', { s: () => ':ready' })
void json
