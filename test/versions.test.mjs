import { test } from 'node:test'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createRequire } from 'node:module'
import * as minigraf from '../minigraf.js'

test('read and commit versions', t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'minigraf-versions-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  createRequire(import.meta.url)('../consumer-test/versions.cjs').versionsContract(minigraf, dir)
})
