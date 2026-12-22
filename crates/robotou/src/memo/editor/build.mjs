// npm ci --ignore-scripts && node build.mjs. Cargo embeds the offline bundle.
import { build } from 'esbuild'
import { readFileSync, writeFileSync, readdirSync } from 'node:fs'
import { gzipSync } from 'node:zlib'

const { outputFiles, metafile } = await build({
  entryPoints: ['editor.js'], bundle: true, target: 'safari16', format: 'iife',
  write: false, minify: true, metafile: true, legalComments: 'inline'
})
const notices = new Map()
for (const file of Object.keys(metafile.inputs)) {
  const root = /^node_modules\/(?:@[^/]+\/)?[^/]+/.exec(file)?.[0]
  if (!root) continue
  const license = readdirSync(root).find(n => /^license(\.|$)/i.test(n))
  if (!license) throw new Error(root)
  const text = readFileSync(root + '/' + license, 'utf8').trim()
  const names = notices.get(text) || new Set()
  names.add(root.slice(13))
  notices.set(text, names)
}
const credits = [...notices].map(([text, names]) => [...names].sort().join(', ') + '\n' + text).join('\n\n')
writeFileSync('LICENSES.txt', credits + '\n')
writeFileSync('app.js.gz', gzipSync('/*!\n' + credits.replaceAll('*/','* /') + '\n*/\n' + outputFiles[0].text, {level:9}))
