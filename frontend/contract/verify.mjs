// Validate responses captured in memory by the disposable real HTTP test.
import fs from 'node:fs'
import { parse } from 'yaml'
import Ajv from 'ajv/dist/2020.js'
import assert from 'node:assert/strict'
const spec = parse(fs.readFileSync(new URL('../../docs/openapi.yaml', import.meta.url), 'utf8'))
const ajv = new Ajv({strictSchema: false, formats: { uuid: /^[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}$/i }})
const validators = new Map()
const routes = Object.keys(spec.paths)
const covered = new Set()
for (const [url, status, body] of JSON.parse(fs.readFileSync(0, 'utf8'))) {
  const path = routes.find(route => new RegExp(`^${route.replace('{id}', '[^/]+')}$`).test(url.split('?')[0]))
  if (!path) { assert.equal(status,404); continue }
  const responses = (spec.paths[path].get ?? spec.paths[path].post).responses
  let response = responses[status] ?? responses.default
  if (response.$ref) response = spec.components.responses[response.$ref.split('/').pop()]
  if (status === 204) assert(!response.content)
  else {
    const schema = (response.content['application/json'] ?? response.content['text/event-stream']).schema
    if (!validators.has(schema)) validators.set(schema, ajv.compile({...schema, components: spec.components}))
    const validate = validators.get(schema)
    assert(validate(body), `${path}: ${ajv.errorsText(validate.errors)}`)
  }
  if (status < 300 || (!process.argv.includes('--worker') && path === '/api/v1/work' && status === 503)) covered.add(path)
}
if (process.argv.includes('--worker')) {
  for (const route of ['/api/v1/work','/api/v1/status','/api/v1/events','/api/v1/operations/{id}']) assert(covered.has(route))
} else assert.deepEqual(covered, new Set(routes))
console.log(`OpenAPI verified: ${covered.size} operations`)
