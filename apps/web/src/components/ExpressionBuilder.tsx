import { createContext, useContext, useState } from 'react'
import type { Json, Workflow } from '../../../../packages/contracts/src/index'
import { Button } from '../design/ui'
import { styles } from '../design/styles'
import { FieldPicker } from './FieldPicker'
import { fieldChoices, fieldPointer } from '../lib/input-hints'
import type { InputHints } from '../lib/input-hints'
import { defaultExpression, expressionOperations, upstreamNodes } from '../lib/expressions'
const operationHelp: Record<string, string> = {
  input: 'Read a field from the data arriving at this node.',
  node: 'Read from a connected upstream node, even when it is not the immediate predecessor.',
  trigger: 'Read from the original event that started this run.',
  workflow: 'Read the workflow ID, name or revision.',
  run: 'Read the run ID or its start time in milliseconds.',
  literal: 'Use a fixed JSON value without reading workflow data.',
  concat: 'Join text values in order. Convert numbers or objects to text first.',
  if: 'Return the second argument when the first is true, otherwise return the third.',
  exists: 'Check whether a field is present. A field containing null still exists.',
  coalesce: 'Use the first argument that is present and non-null.'
}
const object=(v:Json|undefined):Record<string,Json>=>v&&typeof v==='object'&&!Array.isArray(v)?v:{}
export function FixedValue({value,onChange}:{value:Json;onChange:(v:Json)=>void}){
 const [json,setJson]=useState<string|null>(null),[error,setError]=useState('')
 const type=value===null?'null':typeof value==='object'?'json':typeof value
 return <><label>Value type<select value={type} onChange={e=>{setJson(null);setError('');onChange(e.target.value==='number'?0:e.target.value==='boolean'?true:e.target.value==='null'?null:e.target.value==='json'?{}:'')}}><option value="string">Text</option><option value="number">Number</option><option value="boolean">Boolean</option><option value="null">Null</option><option value="json">JSON object or array</option></select></label>
 {type==='boolean'?<label>Value<select value={String(value)} onChange={e=>onChange(e.target.value==='true')}><option value="true">true</option><option value="false">false</option></select></label>:type==='null'?<p>JSON null</p>:type==='json'?<label>JSON value<textarea value={json??JSON.stringify(value,null,2)} onChange={e=>{setJson(e.target.value);try{const parsed=JSON.parse(e.target.value) as Json;if(!parsed||typeof parsed!=='object')throw Error();onChange(parsed);setError('')}catch{setError('Enter a valid JSON object or array. Changes apply only when valid.')}}}/>{error&&<span role="alert">{error}</span>}</label>:<label>Value<input type={type==='number'?'number':'text'} step={type==='number'?'any':undefined} value={json??String(value)} onChange={e=>{if(type==='number'){setJson(e.target.value);if(e.target.value!==''&&Number.isFinite(Number(e.target.value))){onChange(Number(e.target.value));setError('')}else setError('Enter a finite number. Changes apply only when valid.')}else onChange(e.target.value)}} /></label>}{type==='number'&&error&&<p role="alert">{error}</p>}</>
}
type Props={value:Json;onChange:(v:Json)=>void;hints:InputHints;upstream:ReturnType<typeof upstreamNodes>;nodeHints:(id:string)=>InputHints;triggerHints:InputHints;depth?:number;label?:string}
function Expression({value,onChange,hints,upstream,nodeHints,triggerHints,depth=0,label}:Props){const expr=object(value),op=String(expr.op??'literal'),args=Array.isArray(expr.args)?expr.args:[];const source=op==='node'?nodeHints(String(expr.nodeId??'')):op==='trigger'?triggerHints:op==='workflow'?{sample:null,schema:{type:'object',properties:{id:{type:'string'},name:{type:'string'},revision:{type:'integer'}}} as Json}:op==='run'?{sample:null,schema:{type:'object',properties:{id:{type:'string'},startedAtMs:{type:'integer'}}} as Json}:hints
 return <fieldset className={styles.conditionRow}><legend>{label ?? 'Expression'}</legend><label>Operation<select value={op} onChange={e=>onChange(defaultExpression(e.target.value))}>{!expressionOperations.some(o=>o[0]===op)&&<option value={op}>Unsupported: {op}</option>}{expressionOperations.map(([key,label])=><option key={key} value={key}>{label}</option>)}</select></label>
 {operationHelp[op] && <p className={styles.muted}>{operationHelp[op]}</p>}
 {op==='literal'?<FixedValue value={expr.value??null} onChange={value=>onChange({op,value})}/>:['input','node','trigger','run','workflow'].includes(op)?<>{op==='node'&&<label>Upstream step<select value={String(expr.nodeId??'')} onChange={e=>onChange({...expr,nodeId:e.target.value,path:''})}><option value="" disabled>Choose an upstream step…</option>{upstream.map(n=><option key={n.id} value={n.id}>{n.label}</option>)}</select></label>}<FieldPicker key={op+String(expr.nodeId??'')} label="Source field" searchable value={String(expr.path||'$')} choices={fieldChoices(source)} onChange={field=>onChange({...expr,path:fieldPointer(field)})}/><small>Use $ for the whole value. Suggestions come from known fields and sample output.</small></>:depth>=12?<p role="alert">Expression nesting limit reached. Simplify this expression.</p>:args.map((arg,i)=><Expression key={i} value={arg} label={op==='if'?['Condition','Value when true','Value when false'][i]:`Argument ${i+1}`} depth={depth+1} hints={hints} upstream={upstream} nodeHints={nodeHints} triggerHints={triggerHints} onChange={v=>onChange({...expr,args:args.map((a,j)=>i===j?v:a)})}/>)}
 {['concat','coalesce','and','or'].includes(op)&&<><Button disabled={args.length>=16} onClick={()=>onChange({...expr,args:[...args,defaultExpression('literal')]})}>Add argument</Button><Button visual="ghost" disabled={args.length<=1} onClick={()=>onChange({...expr,args:args.slice(0,-1)})}>Remove last argument</Button></>}
 </fieldset>
}
export function ExpressionBuilder({config,workflow,nodeId,hints,nodeHints,triggerHints,onChange}:{config:Record<string,Json>;workflow:Workflow;nodeId:string;hints:InputHints;nodeHints:(id:string)=>InputHints;triggerHints:InputHints;onChange:(c:Record<string,Json>)=>void}){
 const fields=object(config.fields),entries=Object.entries(fields),[name,setName]=useState('');const upstream=upstreamNodes(workflow,nodeId)
 return <section className={styles.conditionBuilder} aria-label="Expression output fields"><p>Build an output object one field at a time. For example, add <code>total</code>, choose Multiply, and select price and quantity as the two input fields.</p>
 <a href="https://github.com/haswalt/kasuri/blob/develop/docs/expressions.md" target="_blank" rel="noreferrer">Expression operations and examples</a>
 {entries.map(([key,value])=><fieldset key={key} className={styles.conditionRow}><legend>Output: {key}</legend><Expression value={value} onChange={v=>onChange({fields:{...fields,[key]:v}})} hints={hints} upstream={upstream} nodeHints={nodeHints} triggerHints={triggerHints}/><Button visual="ghost" onClick={()=>onChange({fields:Object.fromEntries(entries.filter(([k])=>k!==key))})}>Remove {key}</Button></fieldset>)}<label>New output field<input value={name} placeholder="e.g. total" maxLength={128} onChange={e=>setName(e.target.value)}/></label><Button disabled={!name.trim()||Object.hasOwn(fields,name.trim())||entries.length>=32} onClick={()=>{onChange({fields:{...fields,[name.trim()]:defaultExpression('input')}});setName('')}}>Add output field</Button><p>Fields keep their JSON types. Missing values fail unless handled with Exists or First non-null value. Only upstream outputs are available.</p></section>
}

type Scope={workflow:Workflow;nodeId:string;hints:InputHints;nodeHints:(id:string)=>InputHints;triggerHints:InputHints}
/** Set around settings whose values may be {"$expr": …}; editors offer an Expression source only inside it. */
export const ExpressionScope=createContext<Scope|null>(null)
export const isBinding=(v:Json|undefined):v is {$expr:Json}=>!!v&&typeof v==='object'&&!Array.isArray(v)&&Object.keys(v).length===1&&'$expr' in v
export const newBinding=():Json=>({$expr:defaultExpression('input')})
export function BoundValue({value,onChange,label}:{value:{$expr:Json};onChange:(v:Json)=>void;label?:string}){
 const scope=useContext(ExpressionScope);if(!scope)return null
 return <Expression value={value.$expr} onChange={v=>onChange({$expr:v})} hints={scope.hints} upstream={upstreamNodes(scope.workflow,scope.nodeId)} nodeHints={scope.nodeHints} triggerHints={scope.triggerHints} label={label}/>
}
