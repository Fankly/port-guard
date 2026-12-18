#!/usr/bin/env node
/**
 * Refuses to run the front-end toolchain on an unsupported Node.js.
 *
 * `package.json` already declares `engines`, but npm only warns about it: the
 * build then fails much later inside rolldown with a message that says nothing
 * about the real cause ("The requested module 'node:util' does not provide an
 * export named 'styleText'"). Running this first turns that into one actionable
 * line.
 *
 * Usage: node scripts/check-node.mjs
 */
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const here = dirname(fileURLToPath(import.meta.url))
const manifest = JSON.parse(readFileSync(join(here, '..', 'package.json'), 'utf8'))
const requirement = manifest.engines?.node ?? '>=20.19'

/** Parses the first numeric part of a version or range, ignoring pre-release. */
function majorMinor(text) {
  const match = /(\d+)(?:\.(\d+))?/.exec(text)
  return match ? [Number(match[1]), Number(match[2] ?? 0)] : null
}

function meets(actual, required) {
  const [aMajor, aMinor] = actual
  const [rMajor, rMinor] = required
  if (aMajor !== rMajor) return aMajor > rMajor
  return aMinor >= rMinor
}

const current = majorMinor(process.versions.node)
const wanted = majorMinor(requirement)

if (current && wanted && !meets(current, wanted)) {
  const nvmrc = readFileSync(join(here, '..', '.nvmrc'), 'utf8').trim()
  process.stderr.write(
    [
      '',
      `Port Guard 的界面构建需要 Node.js ${requirement}，当前是 v${process.versions.node}。`,
      `角色：本机自带的旧版本无法加载 rolldown/vite 所需的 API，构建会在很晚的位置失败。`,
      '',
      '请切换到项目要求的版本后重试：',
      `  nvm install ${nvmrc} && nvm use ${nvmrc}   # 仓库 .nvmrc 指示 Node ${nvmrc}`,
      '  # 或使用 fnm / volta / mise 等版本管理器',
      '',
    ].join('\n'),
  )
  process.exit(1)
}
