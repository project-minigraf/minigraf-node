import { Cursor, MiniGrafDb, WriteTransaction } from 'minigraf'

type Same<A, B> = (<T>() => T extends A ? 1 : 2) extends (<T>() => T extends B ? 1 : 2) ? true : false

const read: Same<ReturnType<Cursor['snapshotVersion']>, bigint> = true
const committed: Same<ReturnType<WriteTransaction['commitWithVersion']>, bigint | null> = true
const plain: Same<ReturnType<WriteTransaction['commit']>, void> = true
void [read, committed, plain]

const db = MiniGrafDb.inMemory()
const version = db.beginWrite().commitWithVersion()
if (version !== null) {
  const included: boolean = db.query('(query [:find ?n :where [?e :n ?n]])').snapshotVersion() >= version
  void included
}
