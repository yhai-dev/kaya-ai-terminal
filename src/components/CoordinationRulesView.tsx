import { useEffect,useRef,useState } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import * as api from "../lib/coordinationProactivity";
import type { ExternalSourceBinding,ProactiveObservation,ProactiveRule,ProactivityPolicy,StallSample,TriggerClass } from "../lib/coordinationProactivityTypes";
import { useScopedDraft } from "./AppNavigation";
import { confirmDraftLeave, type ScopedDraft } from "../lib/navigationDrafts";

async function hash(value:string){const bytes=await crypto.subtle.digest("SHA-256",new TextEncoder().encode(value));return Array.from(new Uint8Array(bytes),b=>b.toString(16).padStart(2,"0")).join("");}
const parts=(value:string)=>value.split(",").map(s=>s.trim()).filter(Boolean);
type Editor={rule:ProactiveRule;policy_revision:number;previous_revision:number|null;sourceText:string;resourceText:string};
const emptySource={source_id:"",project_id:"",thread_namespace:"",identity:"",source_kind:"external_ci" as ExternalSourceBinding["source_kind"]};
const emptyEvent={source_id:"",source_event_id:"",external_thread_id:"",summary:"",external_status:"updated" as "opened"|"updated"|"succeeded"|"failed"|"closed"};
/** 所有 mutation 都由用户动作触发，投影不进入 persist、不追加 Chat。 */
export function CoordinationRulesView(){
  const {t}=useTranslation("settings");
  const [policy,setPolicy]=useState<ProactivityPolicy|null>(null);
  const policyRef=useRef<ProactivityPolicy|null>(null);
  const [bindings,setBindings]=useState<ExternalSourceBinding[]>([]);
  const [projects,setProjects]=useState<Array<{project_id:string;display_name:string}>>([]);
  const [observations,setObservations]=useState<ProactiveObservation[]|null>(null);
  const [stalls,setStalls]=useState<StallSample[]|null>(null);
  const [busy,setBusy]=useState(false);const [failed,setFailed]=useState(false);
  const [editor,setEditor]=useState<Editor|null>(null);const [criteria,setCriteria]=useState("");
  const [sourceForm,setSourceForm]=useState(emptySource);
  const [eventForm,setEventForm]=useState(emptyEvent);
  const baseline=useRef("");
  const mounted=useRef(false);const pending=useRef(false);
  function applyPolicy(next:ProactivityPolicy|null){
    if(!mounted.current)return;
    policyRef.current=next;setPolicy(next);
  }
  async function refresh(){
    const [next,sources,available]=await Promise.all([api.proactivityGet(),api.externalSourceList(),invoke<Array<{project_id:string;display_name:string}>>("coordination_proactivity_projects")]);
    if(mounted.current){applyPolicy(next??null);setBindings(sources??[]);setProjects(available??[]);}
  }
  useEffect(()=>{mounted.current=true;void refresh().catch(()=>{if(mounted.current)setFailed(true);});return()=>{mounted.current=false;};},[]);
  async function act(operation:()=>Promise<unknown>){
    if(pending.current)return false;pending.current=true;setBusy(true);setFailed(false);
    try{await operation();return mounted.current;}catch{if(mounted.current)setFailed(true);return false;}finally{pending.current=false;if(mounted.current)setBusy(false);}
  }
  const ruleDraft:ScopedDraft={
    id:"coordination:rule",label:t("tool.coordination-rules"),
    isDirty:()=>editor!==null&&JSON.stringify([editor,criteria])!==baseline.current,
    isSaving:()=>pending.current,discard:()=>{setEditor(null);setCriteria("");},
    ...(editor?.previous_revision!=null?{save:()=>act(saveRule)}:{}),
  };
  // 创建是显式命令；已有规则才提供通用保存，注册身份在保存收尾时保持稳定。
  useScopedDraft({...ruleDraft,id:"coordination:existing-rule",isDirty:()=>editor?.previous_revision!=null&&ruleDraft.isDirty(),save:()=>act(saveRule)});
  useScopedDraft({...ruleDraft,id:"coordination:new-rule",isDirty:()=>editor?.previous_revision===null&&ruleDraft.isDirty(),save:undefined});
  useScopedDraft({id:"coordination:source",label:t("proactivity.addSource"),isDirty:()=>JSON.stringify(sourceForm)!==JSON.stringify(emptySource),isSaving:()=>pending.current,discard:()=>setSourceForm(emptySource)});
  useScopedDraft({id:"coordination:event",label:t("proactivity.importEvent"),isDirty:()=>JSON.stringify(eventForm)!==JSON.stringify(emptyEvent),isSaving:()=>pending.current,discard:()=>setEventForm(emptyEvent)});
  async function edit(ruleId?:string){
    if(!policyRef.current)return;
    if((ruleDraft.isDirty()||ruleDraft.isSaving())&&!await confirmDraftLeave(ruleDraft,()=>mounted.current))return;
    // 离开确认可能先保存旧草稿；新编辑器必须从该回执取版本和内容。
    const current=policyRef.current;
    if(!mounted.current||!current)return;
    const rule=ruleId===undefined?undefined:current.rules.find(candidate=>candidate.rule_id===ruleId);
    if(ruleId!==undefined&&!rule){setFailed(true);return;}
    const next:Editor={policy_revision:current.revision,previous_revision:rule?.revision??null,sourceText:rule?.source_ids.join(",")??"",resourceText:rule?.resource_scope.join(",")??"",rule:rule?structuredClone(rule):{
      rule_id:`rule_${crypto.randomUUID()}`,revision:1,enabled:true,summary:"",rule_hash:"",trigger_classes:["agent_progress"],source_ids:[],project_scope:projects[0]?[projects[0].project_id]:[],
      action_scope:["read","dispatch"],resource_scope:[],speculation:"read_only",max_active_work:1,cooldown_ms:900000,
      acceptance_criteria:[],created_by:"local_user",created_at:new Date().toISOString()}};
    const nextCriteria=rule?.acceptance_criteria[0]?.summary??"";
    baseline.current=JSON.stringify([next,nextCriteria]);
    setEditor(next);setCriteria(nextCriteria);
  }
  function updateRule(patch:Partial<ProactiveRule>){setEditor(old=>old?{...old,rule:{...old.rule,...patch}}:null);}
  async function saveRule(){
    if(!editor||!criteria.trim())throw new Error("criteria_required");
    const kind="manual_confirmation",summary=criteria.trim();
    const rule={...editor.rule,source_ids:parts(editor.sourceText),resource_scope:parts(editor.resourceText),acceptance_criteria:[{kind,summary,hash:await hash(JSON.stringify([kind,summary]))}]};
    const next=await api.proactiveRuleUpsert({expected_policy_revision:editor.policy_revision,expected_rule_revision:editor.previous_revision,rule});
    if(mounted.current){applyPolicy(next);setEditor(null);}
  }
  return <section className="agent-tune" aria-label={t("tool.coordination-rules")}>
    <h3>{t("tool.coordination-rules")}</h3>
    {failed&&<p role="alert" className="hint">{t("proactivity.failed")}</p>}
    {!policy&&<p className="hint">{t("proactivity.unavailable")}</p>}
    {policy&&<>
      <div className="form-row">
        <button type="button" disabled={busy} onClick={()=>edit()}>{t("proactivity.newRule")}</button>
        <button type="button" className="ghost-btn" disabled={busy} onClick={()=>void act(async()=>{setObservations(await api.proactivityObservations());})}>{t("proactivity.observations")}</button>
        <button type="button" className="ghost-btn" disabled={busy} onClick={()=>void act(async()=>{setStalls(await api.stallState());})}>{t("proactivity.stalls")}</button>
      </div>
      {policy.rules.map(rule=><div key={rule.rule_id} className="form-row">
        <span>{rule.summary} · {rule.enabled?t("proactivity.enabled"):t("proactivity.disabled")} · {rule.speculation} · {rule.max_active_work} / {rule.cooldown_ms/60000} min</span>
        <button type="button" disabled={busy} onClick={()=>edit(rule.rule_id)}>{t("proactivity.edit")}</button>
        {rule.enabled&&<button type="button" disabled={busy} onClick={()=>void act(async()=>{applyPolicy(await api.proactiveRuleDisable({rule_id:rule.rule_id,expected_policy_revision:policy.revision,expected_rule_revision:rule.revision}));})}>{t("proactivity.disable")}</button>}
      </div>)}
      {editor&&<div className="agents-runtime-form">
        <label>{t("proactivity.goal")}<input value={editor.rule.summary} disabled={busy} maxLength={512} onChange={e=>updateRule({summary:e.target.value})}/></label>
        <p className="hint">{t("proactivity.goalHint")}</p>
        <label>{t("proactivity.projects")}<select multiple value={editor.rule.project_scope} disabled={busy} onChange={e=>updateRule({project_scope:Array.from(e.target.selectedOptions,o=>o.value)})}>{projects.map(p=><option value={p.project_id} key={p.project_id}>{p.display_name}</option>)}</select></label>
        <label>{t("proactivity.trigger")}<select value={editor.rule.trigger_classes[0]} disabled={busy} onChange={e=>updateRule({trigger_classes:[e.target.value as TriggerClass]})}>{["scheduled","task_ready"].includes(editor.rule.trigger_classes[0])&&<option value={editor.rule.trigger_classes[0]} disabled>{t(`proactivity.triggers.${editor.rule.trigger_classes[0]}`)}</option>}{["agent_progress","project_evidence","external_pr","external_ci"].map(k=><option key={k} value={k}>{t(`proactivity.triggers.${k}`)}</option>)}</select></label>
        <label>{t("proactivity.sources")}<input value={editor.sourceText} disabled={busy} onChange={e=>{const value=e.target.value;setEditor(old=>old?{...old,sourceText:value}:null);}} placeholder={t("proactivity.sourcesHint")}/></label>
        <label>{t("proactivity.resources")}<input value={editor.resourceText} disabled={busy} onChange={e=>{const value=e.target.value;setEditor(old=>old?{...old,resourceText:value}:null);}}/></label>
        <label>{t("proactivity.speculation")}<select value={editor.rule.speculation} disabled={busy} onChange={e=>updateRule({speculation:e.target.value as ProactiveRule["speculation"]})}><option value="read_only">{t("proactivity.readOnly")}</option><option value="isolated_worktree">{t("proactivity.isolated")}</option></select></label>
        <p className="hint">{t("proactivity.isolationHint")}</p>
        <fieldset disabled={busy}><legend>{t("proactivity.actions")}</legend>{(["read","dispatch","edit","configure"] as const).map(action=><label key={action}><input type="checkbox" checked={editor.rule.action_scope.includes(action)} onChange={e=>updateRule({action_scope:e.target.checked?[...editor.rule.action_scope,action]:editor.rule.action_scope.filter(a=>a!==action)})}/>{t(`proactivity.action.${action}`)}</label>)}</fieldset>
        <label>{t("proactivity.activeLimit")}<input type="number" min={1} max={4} value={editor.rule.max_active_work} disabled={busy} onChange={e=>updateRule({max_active_work:Number(e.target.value)})}/></label>
        <label>{t("proactivity.cooldown")}<input type="number" min={1} max={1440} value={editor.rule.cooldown_ms/60000} disabled={busy} onChange={e=>updateRule({cooldown_ms:Number(e.target.value)*60000})}/></label>
        <label>{t("proactivity.criteria")}<input value={criteria} disabled={busy} onChange={e=>setCriteria(e.target.value)}/></label>
        <button type="button" disabled={busy} onClick={()=>void act(saveRule)}>{t("proactivity.save")}</button>
        <button type="button" className="ghost-btn" disabled={busy} onClick={()=>void confirmDraftLeave(ruleDraft,()=>mounted.current).then(leave=>{if(leave)ruleDraft.discard();})}>{t("proactivity.cancel")}</button>
      </div>}
      {observations&&(observations.length===0?<p role="status">{t("proactivity.emptyObservations")}</p>:<ul aria-label={t("proactivity.observations")}>{observations.map(o=><li key={o.observation_id}>{o.proposed_goal_summary} · {t(`proactivity.reasons.${o.reason_code}`,{defaultValue:o.reason_code})}</li>)}</ul>)}
      {stalls&&<div>{stalls.map(sample=><div key={sample.assignment_id}><span>{sample.instance.agent_id} · {t(`proactivity.health.${sample.state}`)}</span></div>)}</div>}
      <details><summary>{t("proactivity.external")}</summary>
        <fieldset disabled={busy}>
        <p className="hint">{t("proactivity.externalHint")}</p>
        {bindings.map(b=><div key={b.source_id}><span>{b.source_id} · {b.thread_namespace} · {b.enabled?t("proactivity.enabled"):t("proactivity.disabled")}</span>{b.enabled&&<button type="button" disabled={busy} onClick={()=>void act(async()=>{await api.externalSourceDisable(b.source_id,b.revision);setBindings(await api.externalSourceList());})}>{t("proactivity.disable")}</button>}</div>)}
        <label>{t("proactivity.sourceName")}<input value={sourceForm.source_id} onChange={e=>setSourceForm({...sourceForm,source_id:e.target.value})}/></label>
        <label>{t("proactivity.projects")}<select value={sourceForm.project_id} onChange={e=>setSourceForm({...sourceForm,project_id:e.target.value})}><option value="">{t("proactivity.chooseProject")}</option>{projects.map(p=><option key={p.project_id} value={p.project_id}>{p.display_name}</option>)}</select></label>
        <label>{t("proactivity.sourceType")}<select value={sourceForm.source_kind} onChange={e=>setSourceForm({...sourceForm,source_kind:e.target.value as ExternalSourceBinding["source_kind"]})}><option value="external_ci">CI</option><option value="external_pr">PR</option></select></label>
        <label>{t("proactivity.namespace")}<input value={sourceForm.thread_namespace} onChange={e=>setSourceForm({...sourceForm,thread_namespace:e.target.value})}/></label>
        <label>{t("proactivity.connectionName")}<input value={sourceForm.identity} onChange={e=>setSourceForm({...sourceForm,identity:e.target.value})}/></label>
        <button type="button" disabled={busy} onClick={()=>void act(async()=>{await api.externalSourceUpsert({expected_revision:null,binding:{source_id:sourceForm.source_id,project_id:sourceForm.project_id,source_kind:sourceForm.source_kind,thread_namespace:sourceForm.thread_namespace,source_identity_hash:await hash(sourceForm.identity),enabled:true,revision:1,created_at:new Date().toISOString()}});if(mounted.current)setSourceForm(emptySource);const next=await api.externalSourceList();if(mounted.current)setBindings(next);})}>{t("proactivity.addSource")}</button>
        <label>{t("proactivity.sourceName")}<select value={eventForm.source_id} onChange={e=>setEventForm({...eventForm,source_id:e.target.value})}><option value="">{t("proactivity.chooseSource")}</option>{bindings.filter(b=>b.enabled).map(b=><option key={b.source_id} value={b.source_id}>{b.source_id}</option>)}</select></label>
        <label>{t("proactivity.eventName")}<input value={eventForm.source_event_id} onChange={e=>setEventForm({...eventForm,source_event_id:e.target.value})}/></label>
        <label>{t("proactivity.threadName")}<input value={eventForm.external_thread_id} onChange={e=>setEventForm({...eventForm,external_thread_id:e.target.value})}/></label>
        <label>{t("proactivity.eventStatus")}<select value={eventForm.external_status} onChange={e=>setEventForm({...eventForm,external_status:e.target.value as typeof eventForm.external_status})}>{["opened","updated","succeeded","failed","closed"].map(k=><option key={k} value={k}>{t(`proactivity.status.${k}`)}</option>)}</select></label>
        <label>{t("proactivity.eventSummary")}<input value={eventForm.summary} maxLength={512} onChange={e=>setEventForm({...eventForm,summary:e.target.value})}/></label>
        <button type="button" disabled={busy} onClick={()=>void act(async()=>{const binding=bindings.find(b=>b.source_id===eventForm.source_id);if(!binding)throw new Error("binding_required");await api.externalEventImport(binding.revision,{version:1,source_id:binding.source_id,source_event_id:eventForm.source_event_id,external_thread_id:eventForm.external_thread_id,kind:binding.source_kind,project_id:binding.project_id,actor_kind:"unknown",observed_at:new Date().toISOString(),summary:eventForm.summary||null,artifact_refs:[],external_status:eventForm.external_status});if(mounted.current)setEventForm(emptyEvent);if(observations){const next=await api.proactivityObservations();if(mounted.current)setObservations(next);}})}>{t("proactivity.importEvent")}</button>
        </fieldset>
      </details>
    </>}
    <button type="button" className="ghost-btn" disabled={busy} onClick={()=>void act(refresh)}>{t("proactivity.refresh")}</button>
  </section>;
}
