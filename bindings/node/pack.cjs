// Build in an empty staging directory. No postinstall steps or binary downloads.
const fs = require('node:fs')
const path = require('node:path')
const {execFileSync: run} = require('node:child_process')
const pkg = require('./package.json')
const root = path.resolve(__dirname, '../..')
const [native, output] = process.argv.slice(2).map(s => path.resolve(s))
const dest = path.join(output, 'prebuild')
const main = path.join(output, 'wrapper')
const linux = process.platform === 'linux'
const id = 'foliwarp-' + process.platform + '-' + process.arch + (linux ? '-gnu' : '')
if (!fs.readFileSync(path.join(__dirname,'index.cjs'),'utf8').includes("const version = '"+pkg.version+"'"))
  throw Error('Loader version out of sync')
if (pkg.optionalDependencies[id] !== pkg.version) throw Error('Unsupported platform or missing dependency pin')
const lib = linux ? 'libfoliwarp_native.so' : 'libfoliwarp_native.dylib'
const copy = (from, dir, name) => fs.copyFileSync(path.join(from, name), path.join(dir, name))
for (const dir of [main, dest]) {
  fs.mkdirSync(dir, {recursive: true})
  copy(root, dir, 'LICENSE')
}
for (const file of ['index.d.ts', 'index.cjs', 'package.json', 'README.md']) copy(__dirname, main, file)
copy(root, dest, 'THIRD_PARTY.md')
fs.cpSync(path.join(root, 'licenses'), path.join(dest, 'licenses'), {recursive:true})
for (const vendor of fs.readdirSync(path.join(root,'vendor'))) {
  const base = path.join(root, 'vendor', vendor)
  if (!fs.statSync(base).isDirectory()) continue
  for (const name of fs.readdirSync(base).filter(x => /^(LICENSE|NOTICE)/.test(x))) {
    const to = path.join(dest, 'vendor', vendor)
    fs.mkdirSync(to, {recursive:true})
    copy(base, to, name)
  }
}
fs.mkdirSync(path.join(dest, 'vendor/krilla/icc'), {recursive:true})
copy(root, dest, 'vendor/krilla/icc/LICENSE')
copy(native, dest, lib)
copy(native, dest, 'Notices.txt')
const bin = { name: id, version: pkg.version, license: pkg.license, author: pkg.author,
  repository: pkg.repository, description: 'Native library for ' + pkg.name + ' on ' + id.slice(9),
  main:'./foliwarp.node', engines:pkg.engines, os:[process.platform], cpu:[process.arch],
  ...(linux ? {libc:['glibc']} : {}) }
fs.writeFileSync(path.join(dest,'package.json'), JSON.stringify(bin, null, 2)+'\n')
const flags = ['-O3', '-fPIC', '-fvisibility=hidden', '-DNAPI_VERSION=8','-DFW_NPM_VERSION='+JSON.stringify(pkg.version),
  '-I'+path.resolve(process.execPath,'../../include/node'), '-I'+path.join(root, 'bindings/native/include'),
  ...(linux ? ['-shared','-Wl,-rpath,$ORIGIN'] : ['-bundle','-undefined','dynamic_lookup','-Wl,-rpath,@loader_path'])]
for (const [file, target] of [['node/addon.c',path.join(dest,'foliwarp.node')],
                             ['native/examples/node_buffer.c',path.join(output,'baseline.node')]]) {
  run('cc', [...flags,path.join(root,'bindings',file),'-L'+dest,'-lfoliwarp_native','-o',target], {stdio:'inherit'})
}
copy(native, output, lib)
for (const dir of [main,dest]) run('npm',['pack','--ignore-scripts','--silent','--pack-destination',output],{cwd:dir,stdio:'inherit'})
