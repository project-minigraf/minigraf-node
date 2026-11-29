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
