import { versionedTestClient } from './versioned-test-client.mjs'
import assert from 'node:assert/strict'
import { sleep } from './runtime-checks.mjs'
export async function checkHttp(origin){
 let cookie='';const authorization='Basic '+Buffer.from('test:runtime-check').toString('base64')
 const versionClient=versionedTestClient()
 async function api(path,method='GET',body){body=versionClient.prepare(path,method,body);const r=await fetch(`${origin}/api/${path}`,{method,headers:{cookie,Authorization:authorization,...(body?{'Content-Type':'application/json'}:{})},...(body?{body:JSON.stringify(body)}:{})});if(r.headers.has('set-cookie'))cookie=r.headers.get('set-cookie').split(';')[0];assert.ok(r.ok,`${path} ${r.status} ${await r.clone().text()}`);return versionClient.remember(await r.json())}
 async function workflow(config,extra=[],retry){const doc={schemaVersion:1,id:'http-check',name:'HTTP check',description:'',status:'draft',revision:0,updatedAt:'',nodes:[{id:'start',type:'Manual Trigger',label:'Start',config:{}},{id:'http',type:'HTTP Request',label:'HTTP',timeoutMs:config.timeoutMs||30000,config:{url:'https://fixture.example/items',...config},...(retry?{retry}:{})},...extra],edges:[]};doc.nodes.slice(1).forEach((n,i)=>doc.edges.push({id:'e'+i,source:doc.nodes[i].id,target:n.id}));await api('workflows/http-check','PUT',doc)}
 async function start(mode='run'){return api('runs','POST',{workflowId:'http-check',mode,input:{name:'Ada'}})}
 async function finish(run){for(let i=0;i<100&&run.status==='running';i++){await sleep(100);run=await api('runs/'+run.id)}return run}
 const workspace=await api('workspace');assert.ok(workspace.connectors.some(connector=>connector.kind==='HTTP Request'))
 await workflow({},[{id:'filter',type:'Filter',label:'Active only',config:{arrayPointer:'/body/items',pointer:'/active',equals:'true'}},{id:'sort',type:'Sort',label:'Sort names',config:{pointer:'/name'}}]);let run=await finish(await start());assert.equal(run.status,'succeeded',JSON.stringify(run));assert.deepEqual(run.nodes.find(n=>n.id==='sort').output,[{name:'A',active:true},{name:'B',active:true}])
 await workflow({url:'https://fixture.example/echo',method:'POST',body:{record:{$input:'/name'}},query:{q:{$input:'/name'}}});run=await finish(await start());assert.equal(run.status,'succeeded');const output=run.nodes.find(n=>n.id==='http').output;assert.equal(output.body.method,'POST');assert.deepEqual(output.body.body,{record:'Ada'});assert.equal(output.body.query,'Ada');assert.ok(output.body.key);assert.equal('headers' in output,false)
 await workflow({url:'https://fixture.example/retry'},[],{maxAttempts:2,delayMs:50,maxDelayMs:50});run=await finish(await start());assert.equal(run.status,'succeeded');assert.equal(run.nodes.find(n=>n.id==='http').attempts,2)
 // Retry-After: the retry waits at least as long as the upstream asked (1 s,
 // well past the 50 ms backoff)...
 await workflow({ url: 'https://fixture.example/retry-after' }, [], { maxAttempts: 2, delayMs: 50, maxDelayMs: 5000 })
 run = await finish(await start())
 assert.equal(run.status, 'succeeded')
 assert.equal(run.nodes.find(n => n.id === 'http').attempts, 2)
 assert.ok(run.nodes.find(n => n.id === 'http').output.body.waitedMs >= 950, JSON.stringify(run.nodes.find(n => n.id === 'http').output))
 // ...and a node doesn't retry early when asked to wait longer than its maxDelayMs.
 await workflow({ url: 'https://fixture.example/retry-after-long' }, [], { maxAttempts: 3, delayMs: 50, maxDelayMs: 5000 })
 run = await finish(await start())
 assert.equal(run.status, 'failed')
 assert.equal(run.nodes.find(n => n.id === 'http').attempts, 1)
 // Body types: text, form and multipart arrive as the upstream expects.
 const sent = async (config) => { await workflow({ url: 'https://fixture.example/upload', method: 'POST', ...config }); const done = await finish(await start()); assert.equal(done.status, 'succeeded', JSON.stringify(done)); return done.nodes.find(n => n.id === 'http').output.body }
 assert.deepEqual(await sent({ bodyType: 'text', body: 'plain words' }), { type: 'text/plain; charset=utf-8', text: 'plain words' })
 assert.deepEqual(await sent({ bodyType: 'form', body: { grant_type: 'client_credentials', name: { $input: '/name' } } }), { type: 'application/x-www-form-urlencoded', text: 'grant_type=client_credentials&name=Ada' })
 assert.deepEqual(await sent({ bodyType: 'multipart', body: { greeting: 'hello "there"', name: { $input: '/name' } } }), { type: 'multipart', fields: { greeting: 'hello "there"', name: 'Ada' } })
 // Expression values are resolved by the engine before the request is built.
 assert.deepEqual(await sent({ body: { greeting: { $expr: { op: 'concat', args: [{ op: 'literal', value: 'Hello ' }, { op: 'trigger', path: '/name' }] } }, count: { $expr: { op: 'add', args: [{ op: 'literal', value: 1 }, { op: 'literal', value: 2 }] } } } }), { type: 'application/json', text: '{"count":3,"greeting":"Hello Ada"}' })
 // Saving a response as a file needs the FILES bucket, which this installation doesn't bind.
 await workflow({ url: 'https://fixture.example/report.pdf', responseType: 'file' })
 run = await finish(await start())
 assert.equal(run.status, 'failed')
 assert.equal(run.nodes.find(n => n.id === 'http').error, 'invalid_config', JSON.stringify(run.nodes.find(n => n.id === 'http')))
 for(const [url,error] of [['https://private-dns.example/items','egress_denied'],['https://mixed-dns.example/items','egress_denied'],['https://private.internal/items','egress_denied'],['https://fixture.example/redirect','external'],['https://fixture.example/oversize','budget_exceeded'],['https://fixture.example/invalid','invalid_response']]){await workflow({url});run=await finish(await start());assert.equal(run.status,'failed');assert.equal(run.nodes.find(n=>n.id==='http').error,error)}
 await workflow({url:'https://unapproved.example/items'});run=await finish(await start());assert.equal(run.status,'succeeded')
 await workflow({url:'https://fixture.example/auth',authentication:'basic',username:'api-user',passwordSecret:'api_password',headers:{'X-Tenant':'team-a','X-Api-Key':{$secret:'api_key'}}});run=await finish(await start());assert.equal(run.status,'succeeded',JSON.stringify(run));let authOutput=run.nodes.find(n=>n.id==='http').output.body;assert.equal(authOutput.authenticated,true);assert.equal(authOutput.authorization,'[REDACTED]');assert.equal(authOutput.apiKey,'[REDACTED]');assert.equal(authOutput.password,'[REDACTED]');const visible=JSON.stringify({run,workspace:await api('workspace')});for(const secret of ['super-private-password','private-api-key',Buffer.from('api-user:super-private-password').toString('base64')])assert.equal(visible.includes(secret),false)
 await workflow({url:'https://fixture.example/bearer',headers:{Authorization:{$secret:'bearer'}}});run=await finish(await start());assert.equal(run.status,'succeeded');assert.equal(run.nodes.find(n=>n.id==='http').output.body.authenticated,true);assert.equal(run.nodes.find(n=>n.id==='http').output.body.echo,'[REDACTED]')
 for (const [mode, headers] of [
   ['bearer', { Authorization: 'Bearer synthetic-bearer' }],
   ['scheme', { authorization: 'Api-Key synthetic-key' }],
   ['header', { 'Api-Key': 'synthetic-key' }]
 ]) {
   await workflow({ url: `https://fixture.example/custom-auth?mode=${mode}`, authentication: 'none', headers })
   assert.equal((await api('workflows/http-check/publish', 'POST')).status, 'active')
   run = await finish(await start())
   assert.equal(run.status, 'succeeded', JSON.stringify(run))
   assert.deepEqual(run.nodes.find(node => node.id === 'http').output.body,
     { authenticated: true, echo: '[REDACTED]', token: '[REDACTED]' })
 }
 const alias = 'fixture-credential'
 const secretPath = `secrets/${alias}`
 const targetOrigin = 'https://fixture.example'
 const first = 'vault-fixture-first'
 const rotated = 'vault-fixture-rotated'
 assert.equal((await api('secrets')).configured, true)
 assert.equal(JSON.stringify(await api(secretPath, 'POST', { origin: targetOrigin, value: first })).includes(first), false)
 assert.deepEqual((await api('secrets')).secrets.map(({ alias, origin }) => ({ alias, origin })), [{ alias, origin: targetOrigin }])
 const otherWorkspace = await fetch(`${origin}/api/secrets`, { headers: { Authorization: authorization } })
 assert.deepEqual((await otherWorkspace.json()).secrets, [])
 await workflow({ url: `${targetOrigin}/custom-auth?mode=vault`, authentication: 'none', headers: { Authorization: `Bearer {{ secrets.${alias} }}` } })
 run = await finish(await start())
 assert.equal(run.status, 'succeeded', JSON.stringify(run))
 assert.deepEqual(run.nodes.find(node => node.id === 'http').output.body,
   { authenticated: true, echo: '[REDACTED]', token: '[REDACTED]' })
 await workflow({ url: `${targetOrigin}/custom-auth?mode=vault_basic`, authentication: 'basic', username: 'api-user', passwordSecret: `{{ secrets.${alias} }}` })
 run = await finish(await start())
 assert.equal(run.status, 'succeeded', JSON.stringify(run))
 assert.deepEqual(run.nodes.find(node => node.id === 'http').output.body,
   { authenticated: true, echo: '[REDACTED]', token: '[REDACTED]' })
 assert.equal(JSON.stringify(await api(secretPath, 'PUT', { value: rotated })).includes(rotated), false)
 await workflow({ url: `${targetOrigin}/custom-auth?mode=rotated`, headers: { Authorization: `Api-Key {{ secrets.${alias} }}` } })
 run = await finish(await start())
 assert.equal(run.status, 'succeeded', JSON.stringify(run))
 const surfaces = JSON.stringify({ run, workspace: await api('workspace'), audit: await api('audit') })
 for (const value of [first, rotated]) assert.equal(surfaces.includes(value), false)
 await workflow({ url: 'https://unapproved.example/custom-auth?mode=rotated', headers: { Authorization: `Api-Key {{ secrets.${alias} }}` } })
 run = await finish(await start())
 assert.equal(run.nodes.find(node => node.id === 'http').error, 'egress_denied')
 await api(secretPath, 'DELETE')
 assert.deepEqual((await api('secrets')).secrets, [])
 await workflow({ url: `${targetOrigin}/custom-auth?mode=rotated`, headers: { Authorization: `Api-Key {{ secrets.${alias} }}` }, simulationResponse: { status: 200, body: { simulated: true } } })
 run = await finish(await start())
 assert.equal(run.status, 'failed')
 run = await finish(await start('simulation'))
 assert.equal(run.status, 'succeeded')
 await workflow({url:'https://fixture.example/auth',authentication:'basic',username:'api-user',passwordSecret:'not_configured'});run=await finish(await start());assert.equal(run.status,'failed');assert.equal(run.nodes.find(n=>n.id==='http').error,'missing_input')
 // Installation secrets go only where the operator bound them: not to another host,
 // and an unbound (plain) alias nowhere while egress is unrestricted.
 for (const [url, header] of [['https://elsewhere.example/bearer', { $secret: 'bearer' }], ['https://fixture.example/bearer', { $secret: 'incoming_key' }]]) {
  await workflow({ url, headers: { Authorization: header } })
  run = await finish(await start())
  assert.equal(run.status, 'failed', url)
  assert.equal(run.nodes.find(n => n.id === 'http').error, 'egress_denied', url)
 }
 await workflow({url:'https://fixture.example/slow',timeoutMs:100});run=await finish(await start());assert.equal(run.status,'failed');assert.equal(run.nodes.find(n=>n.id==='http').error,'timeout')
 await workflow({url:'https://fixture.example/slow'});run=await start();await sleep(300);await api(`runs/${run.id}/cancel`,'POST');await sleep(1700);run=await api('runs/'+run.id);assert.equal(run.status,'cancelled')
 await workflow({url:'https://unapproved.example/never-called',simulationResponse:{status:200,body:{simulated:true}}});run=await start('simulation');assert.equal(run.status,'succeeded');assert.deepEqual(run.nodes.find(n=>n.id==='http').output.body,{simulated:true})
 console.log('HTTP checks passed: custom authentication validation and dispatch, workspace vault lifecycle and origin checks, installation secrets bound to their origins, response redaction, retries (with Retry-After), redirects, response bounds, cancellation and offline simulation.')
}

export async function checkRestrictedHttp(origin){
 let cookie='';const authorization='Basic '+Buffer.from('test:runtime-check').toString('base64')
 const versionClient=versionedTestClient()
 async function api(path,method='GET',body){body=versionClient.prepare(path,method,body);const r=await fetch(`${origin}/api/${path}`,{method,headers:{cookie,Authorization:authorization,...(body?{'Content-Type':'application/json'}:{})},...(body?{body:JSON.stringify(body)}:{})});if(r.headers.has('set-cookie'))cookie=r.headers.get('set-cookie').split(';')[0];assert.ok(r.ok);return versionClient.remember(await r.json())}
 for(const [host,status]of [['unapproved.example','failed'],['fixture.example','succeeded'],['private.internal','succeeded'],['other.internal','failed']]){
  const doc={schemaVersion:1,id:'policy-check',name:'Policy check',description:'',status:'draft',revision:0,updatedAt:'',nodes:[{id:'start',type:'Manual Trigger',label:'Start',config:{}},{id:'http',type:'HTTP Request',label:'HTTP',config:{url:`https://${host}/items`}}],edges:[{id:'edge',source:'start',target:'http'}]}
  await api('workflows/policy-check','PUT',doc);let run=await api('runs','POST',{workflowId:doc.id,mode:'run',input:{}});for(let i=0;i<100&&run.status==='running';i++){await sleep(100);run=await api('runs/'+run.id)}assert.equal(run.status,status,host);if(status==='failed')assert.equal(run.nodes.find(n=>n.id==='http').error,'egress_denied')
 }
 console.log('HTTP policy checks passed: optional host restriction and explicit private-host opt-in.')
}

export async function checkAnonymousSecrets(origin){
 let cookie=''
 const versionClient=versionedTestClient()
 async function api(path,method='GET',body){body=versionClient.prepare(path,method,body);const r=await fetch(`${origin}/api/${path}`,{method,headers:{cookie,...(body?{'Content-Type':'application/json'}:{})},...(body?{body:JSON.stringify(body)}:{})});if(r.headers.has('set-cookie'))cookie=r.headers.get('set-cookie').split(';')[0];assert.ok(r.ok);return versionClient.remember(await r.json())}
 const doc={schemaVersion:1,id:'anonymous-check',name:'Anonymous credential check',status:'draft',updatedAt:'',nodes:[{id:'start',type:'Manual Trigger',label:'Start',config:{}},{id:'http',type:'HTTP Request',label:'HTTP',config:{url:'https://fixture.example/auth',authentication:'basic',username:'api-user',passwordSecret:'api_password'}}],edges:[{id:'edge',source:'start',target:'http'}]}
 await api('workflows/anonymous-check','PUT',doc);let run=await api('runs','POST',{workflowId:doc.id,mode:'run',input:{}});for(let i=0;i<100&&run.status==='running';i++){await sleep(100);run=await api('runs/'+run.id)}assert.equal(run.status,'failed');assert.equal(run.nodes.find(n=>n.id==='http').error,'egress_denied')
 console.log('Anonymous use of installation HTTP secrets blocked.')
}
