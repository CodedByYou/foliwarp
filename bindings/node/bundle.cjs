// Stage only the declared addon, shared library and notices from each build.
// Keep each pair together so dependent libraries resolve next to the addon.
'use strict'
const fs = require('node:fs')
const path = require('node:path')
const pkg = require('./package.json')
const libs = {
  'win32-x64': 'foliwarp_native.dll',
  'darwin-arm64': 'libfoliwarp_native.dylib',
  'linux-x64-gnu': 'libfoliwarp_native.so',
  'linux-arm64-gnu': 'libfoliwarp_native.so'
}

function stage(main, builds, all = true) {
  const seen = new Set()
  const copy = (src, dest, name) => fs.copyFileSync(path.join(src, name), path.join(dest, name))
  const root = path.join(main, 'prebuilds')
  fs.mkdirSync(root)
  for (const build of builds) {
    const meta = JSON.parse(fs.readFileSync(path.join(build, 'package.json'), 'utf8'))
    const id = meta.name.slice(pkg.name.length + 1)
    if (!Object.hasOwn(libs, id) || meta.name !== pkg.name + '-' + id ||
        meta.version !== pkg.version || seen.has(id)) {
      throw new Error('Unexpected, duplicated or mismatched native build: ' + meta.name)
    }
    seen.add(id)
    const dest = path.join(root, id)
    fs.mkdirSync(dest)
    for (const file of ['foliwarp.node', libs[id], 'Notices.txt']) copy(build, dest, file)
  }
  if (!seen.size || (all && seen.size !== Object.keys(libs).length)) {
    throw new Error('Provide a matching build for every supported platform')
  }
  for (const file of ['index.d.ts', 'index.cjs', 'package.json', 'README.md']) copy(__dirname, main, file)
  for (const file of ['LICENSE', 'THIRD_PARTY.md']) copy(builds[0], main, file)
  for (const folder of ['licenses', 'vendor']) {
    fs.cpSync(path.join(builds[0], folder), path.join(main, folder), {recursive: true})
  }
}
if (require.main === module) {
  const [main, ...builds] = process.argv.slice(2)
  fs.mkdirSync(main)
  stage(main, builds)
}
module.exports = {stage, libs}
