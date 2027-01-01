// Native packages carry their own licenses and are selected by npm at install time.
'use strict'
const fs = require('node:fs')
const path = require('node:path')
const {isDeepStrictEqual} = require('node:util')
const pkg = require('./package.json')
const libs = {
  'win32-x64': 'foliwarp_native.dll',
  'darwin-arm64': 'libfoliwarp_native.dylib',
  'linux-x64-gnu': 'libfoliwarp_native.so',
  'linux-arm64-gnu': 'libfoliwarp_native.so'
}
const prefix = '@codedbyyou/foliwarp-'
const nativeVersion = fs.readFileSync(path.join(__dirname, '../../Cargo.toml'), 'utf8')
  .match(/^version = "([^"]+)"/m)[1]
const loader = fs.readFileSync(path.join(__dirname, 'index.cjs'), 'utf8')
const pins = Object.fromEntries(Object.keys(libs).map(id => [prefix + id, nativeVersion]))
if (!isDeepStrictEqual(pkg.optionalDependencies, pins) ||
    !loader.includes("const version = '" + nativeVersion + "'") ||
    !Object.keys(pins).every(name => loader.includes("require('" + name + "')"))) {
  throw Error('The Node loader and optional dependencies must match the native release')
}

function nativePackage(id) {
  if (!Object.hasOwn(libs, id)) throw Error('Unsupported native target ' + id)
  const [os, cpu] = id.split('-')
  return {
    name: prefix + id, version: nativeVersion, license: pkg.license, author: pkg.author,
    repository: pkg.repository, description: 'Native PDF and PNG renderer for Foliwarp on ' + id,
    main: './foliwarp.node', engines: pkg.engines, os: [os], cpu: [cpu],
    ...(os === 'linux' ? {libc: ['glibc']} : {}),
    files: ['foliwarp.node', libs[id], 'LICENSE', 'Notices.txt', 'THIRD_PARTY.md', 'licenses', 'vendor'],
    publishConfig: {access: 'public'}
  }
}

function writeNativeMetadata(dir, id) {
  const meta = nativePackage(id)
  fs.writeFileSync(path.join(dir, 'package.json'), JSON.stringify(meta, null, 2) + '\n')
  fs.writeFileSync(path.join(dir, 'README.md'), [
    '# Foliwarp for ' + id, '',
    'This package contains the native Node-API addon and rendering library for ' + id + '.',
    'Install [foliwarp](https://www.npmjs.com/package/foliwarp) to get the JavaScript API,',
    'TypeScript declarations and the correct binary for your platform.', '',
    'Keep optional dependencies enabled. No install scripts are required.', ''
  ].join('\n'))
}

function stage(main, builds, all = true) {
  const seen = new Set()
  for (const dir of builds) {
    const meta = JSON.parse(fs.readFileSync(path.join(dir, 'package.json'), 'utf8'))
    const id = meta.name.slice(prefix.length)
    if (!isDeepStrictEqual(meta, nativePackage(id)) || seen.has(id)) {
      throw Error('Unexpected, duplicated or mismatched native build: ' + meta.name)
    }
    seen.add(id)
    for (const file of meta.files) fs.statSync(path.join(dir, file))
  }
  if (!seen.size || (all && seen.size !== Object.keys(libs).length)) {
    throw Error('Provide a matching build for every supported platform')
  }
  for (const file of ['index.d.ts', 'index.cjs', 'package.json', 'README.md']) {
    fs.copyFileSync(path.join(__dirname, file), path.join(main, file))
  }
  fs.copyFileSync(path.join(__dirname, '../../LICENSE'), path.join(main, 'LICENSE'))
}
if (require.main === module) {
  const [main, ...builds] = process.argv.slice(2)
  fs.mkdirSync(main)
  stage(main, builds)
}
module.exports = {stage, libs, nativeVersion, writeNativeMetadata}
