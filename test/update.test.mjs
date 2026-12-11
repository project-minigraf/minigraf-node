import { test } from 'node:test'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { MiniGrafDb } from '../minigraf.js'
import contract from '../consumer-test/update.cjs'

test('bounded updates, typed bindings, atomic retry, lifecycle and reentry', t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'minigraf-update-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  contract.updateContract(MiniGrafDb, dir)
})
