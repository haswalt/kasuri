import assert from 'node:assert/strict'
import { setTimeout as sleep } from 'node:timers/promises'
import { readFileSync } from 'node:fs'
import { versionedTestClient } from './versioned-test-client.mjs'

export async function checkAiAgent(origin, restart) {
  const versions = versionedTestClient()
  const Authorization = 'Basic ' + Buffer.from('test:runtime-check').toString('base64')
  let cookie = ''
  async function api(path, method = 'GET', body) {
    const prepared = versions.prepare(path, method, body)
    const response = await fetch(origin + '/api/' + path, {
      method, headers: { Authorization, cookie, ...(prepared ? {'Content-Type':'application/json'} : {}) },
      body: JSON.stringify(prepared)
    })
    if (response.headers.has('set-cookie')) cookie = response.headers.get('set-cookie').split(';')[0]
    const text = await response.text()
    assert.ok(response.ok, `${path} ${response.status}: ${text}`)
    return versions.remember(JSON.parse(text))
  }
  await api('workspace')
  const workspaceId = cookie.split('=')[1].split('.')[0]
  const gateway = {accountId:'0123456789abcdef0123456789abcdef',gatewayId:'kasuri',apiToken:'fixture-ai-token',workspaceIds:[workspaceId]}
  const mcp = {url:'https://fixture.example/mcp-client',workspaceIds:[workspaceId],allowedTools:['check_availability','returns_error'],bearerToken:'fixture-mcp-token'}
  const settings = {AI_GATEWAY:JSON.stringify(gateway),MCP_CONNECTIONS:JSON.stringify({availability:mcp})}

  async function run(workflowId, mode = 'run') {
    let record = await api('runs','POST',{workflowId,mode,input:{}})
    for (let i=0;record.status==='running'&&i<100;i++) { await sleep(100); record=await api('runs/'+record.id) }
    return record
  }
  // The shipped example simulates with its fixture and calls nothing.
  const example = JSON.parse(readFileSync('examples/workflows/42-ai-agent-booking-reply.json','utf8'))
  await api('workflows/'+example.id,'PUT',example)
  const simulated = await run(example.id,'simulation')
  assert.equal(simulated.status,'succeeded',JSON.stringify(simulated))
  assert.equal(simulated.nodes.find(n=>n.id==='agent').output.json.available,true)
  assert.equal(simulated.nodes.find(n=>n.id==='handoff').status,'skipped')

  const workflow = {schemaVersion:2,id:'ai-agent-check',name:'AI Agent check',description:'',status:'draft',revision:0,updatedAt:'',
    nodes:[{id:'start',type:'Manual Trigger',label:'Start',config:{}},{id:'agent',type:'AI Agent',label:'Agent',config:{}}],
    edges:[{id:'e',source:'start',target:'agent'}]}
  async function agent(config) {
    workflow.nodes[1].config = config
    await api('workflows/'+workflow.id,'PUT',workflow)
    const result = await run(workflow.id)
    assert(!JSON.stringify(result).includes('fixture-ai-token'))
    return [result, result.nodes.find(n=>n.id==='agent')]
  }
  const tool = example.nodes.find(n=>n.id==='agent').config
  const withTools = {...tool,tools:[{connection:'availability',tool:'check_availability'}],prompt:'Is 12 June 2027 free?'}
  delete withTools.simulationResponse

  await restart({})
  assert.equal((await agent({model:'fixture/text',prompt:'Ada'}))[1].error,'missing_binding')

  await restart(settings)
  let [result, node] = await agent({model:'fixture/text',instructions:{$expr:{op:'literal',value:'Be brief.'}},prompt:'Ada'})
  assert.equal(result.status,'succeeded',JSON.stringify(result))
  assert.equal(node.output.text,'Be brief. Hello Ada')
  assert.deepEqual(node.output.usage,{inputTokens:10,outputTokens:5})
  assert.deepEqual(node.output.toolCalls,[])

  ;[result, node] = await agent(withTools)
  assert.equal(result.status,'succeeded',JSON.stringify(result))
  assert.deepEqual(node.output.json,{reply:'12 June 2027 is free.',available:true,needsReview:false})
  assert.deepEqual(node.output.toolCalls,[{id:'call_2',connection:'availability',tool:'check_availability',arguments:{date:'2027-06-12'},ok:true}])
  assert.deepEqual(node.output.usage,{inputTokens:20,outputTokens:10})

  for (const [config, error] of [
    [{model:'fixture/fail',prompt:'Ada'},'external'],
    [{...withTools,model:'fixture/rogue'},'invalid_response'],
    [{...withTools,model:'fixture/loop',maxToolCalls:2},'budget_exceeded'],
    [{...withTools,tools:[{connection:'availability',tool:'hidden'}]},'egress_denied'],
    [{...withTools,tools:[{connection:'missing',tool:'check_availability'}]},'missing_input'],
  ]) {
    ;[result, node] = await agent(config)
    assert.equal(result.status,'failed',JSON.stringify(result))
    assert.equal(node.error,error,JSON.stringify(config))
  }
  await restart({...settings,AI_GATEWAY:JSON.stringify({...gateway,workspaceIds:[]})})
  assert.equal((await agent({model:'fixture/text',prompt:'Ada'}))[1].error,'egress_denied')
  await restart({})
  console.log('Passed: AI Agent simulation, gateway calls, expression instructions, MCP tool loop, JSON schema output, redaction, budgets, refused tools and workspace enforcement.')
}
