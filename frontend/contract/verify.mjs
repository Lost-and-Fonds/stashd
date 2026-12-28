// Validate responses captured in memory by the disposable real HTTP test.
import fs from 'node:fs'
import { parse } from 'yaml'
import Ajv from 'ajv/dist/2020.js'
import assert from 'node:assert/strict'
const spec = parse(fs.readFileSync(new URL('../../docs/openapi.yaml', import.meta.url), 'utf8'))
const ajv = new Ajv({strictSchema: false})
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
    const schema = response.content['application/json'].schema
    assert(ajv.validate({...schema, components: spec.components}, body), `${path}: ${ajv.errorsText()}`)
  }
  if (status < 300) covered.add(path)
}
assert.deepEqual(covered, new Set(routes))
console.log(`OpenAPI verified: ${covered.size} operations`)
