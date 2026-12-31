import {readFileSync,writeFileSync,mkdtempSync,rmSync} from 'node:fs';
import {execFileSync} from 'node:child_process';
import {tmpdir} from 'node:os';import {join} from 'node:path';
export function buildStandaloneTracker() {
const source=readFileSync(new URL('../../../src-tauri/src/verify_slow_discovery.rs',import.meta.url),'utf8');
const cut=source.indexOf('#[tauri::command]');if(cut<0)throw new Error('source layout changed');
const logic=source.slice(0,cut).replace('#[derive(serde::Serialize)]','#[derive(Debug)]').replace(/^\/\/!.*\n/,'');
const pre=`mod pty_tauri { #[derive(Clone,Debug,PartialEq,Eq)] pub struct PtyObservationIdentity {pub session_id:String,pub writer_registration:String} }
mod kaya_core {pub mod agents {pub mod observation {pub mod feed {pub struct ObservationFrame<T,E> {pub epoch:String,pub revision:u64,pub gap:bool,pub value:T,pub _edge:std::marker::PhantomData<E>} }}}}
mod agent_observation_commands {pub mod feed {
 use crate::pty_tauri::PtyObservationIdentity;use std::time::Instant;
 pub struct Anchor {pub pane_id:String,pub agent_id:String,pub generation:String,pub pty:PtyObservationIdentity}
 pub struct FeedInstance {pub pane_id:String,pub agent_id:String,pub generation:Option<String>,pub session_id:Option<String>,pub anchor:Option<Anchor>,pub projection:Option<()>,pub screen_captured_at:Option<Instant>}
 pub struct ObservationFeedValue {pub initialized:bool,pub instances:Vec<FeedInstance>}
 pub struct ObservationEdge;
}}
`;
const main=`fn main(){
 use crate::agent_observation_commands::feed::{Anchor,FeedInstance,ObservationFeedValue,ObservationEdge};
 use crate::kaya_core::agents::observation::feed::ObservationFrame;
 let case=std::env::args().nth(1).unwrap();let mut tracker=Tracker::default();let at=Instant::now();let pty=PtyObservationIdentity{session_id:"s".into(),writer_registration:"w".into()};
 let candidate=Candidate{pane:"p".into(),agent:"codex".into(),generation:"g".into(),pty:pty.clone(),captured_at:at,scan_seq:if case=="earlier"{31}else{32},slow:case!="hot" && case!="hot_then_slow"};
 if case=="old_gap" { let g:ObservationFrame<ObservationFeedValue,ObservationEdge>=ObservationFrame{epoch:"e".into(),revision:5,gap:true,value:ObservationFeedValue{initialized:true,instances:vec![]},_edge:std::marker::PhantomData};published(&mut tracker,&g); }
 let baselineRows=if case=="target_in_baseline" { vec![FeedInstance{pane_id:"p".into(),agent_id:"codex".into(),generation:None,session_id:None,anchor:None,projection:None,screen_captured_at:None}] } else { vec![] };
 let baseline:ObservationFrame<ObservationFeedValue,ObservationEdge>=ObservationFrame{epoch:"e".into(),revision:10,gap:false,value:ObservationFeedValue{initialized:true,instances:baselineRows},_edge:std::marker::PhantomData};if case!="no_baseline" {published(&mut tracker,&baseline);}
 if case=="reordered" { let g:ObservationFrame<ObservationFeedValue,ObservationEdge>=ObservationFrame{epoch:"e".into(),revision:9,gap:false,value:ObservationFeedValue{initialized:true,instances:vec![]},_edge:std::marker::PhantomData};published(&mut tracker,&g); }
 tracker.stage_scan("p",Some(candidate.clone()),"e",10,false);
 if case=="evicted" { for revision in 11..=74 { let f:ObservationFrame<ObservationFeedValue,ObservationEdge>=ObservationFrame{epoch:"e".into(),revision,gap:false,value:ObservationFeedValue{initialized:true,instances:vec![]},_edge:std::marker::PhantomData};published(&mut tracker,&f); } }
 if case=="prior_gap" { let gap:ObservationFrame<ObservationFeedValue,ObservationEdge>=ObservationFrame{epoch:"e".into(),revision:11,gap:true,value:ObservationFeedValue{initialized:true,instances:vec![]},_edge:std::marker::PhantomData};published(&mut tracker,&gap); }
 let mut anchor=Anchor{pane_id:"p".into(),agent_id:"codex".into(),generation:"g".into(),pty:pty.clone()};
 if case=="anchor_pane"{anchor.pane_id="wrong".into();}if case=="anchor_agent"{anchor.agent_id="wrong".into();}if case=="anchor_generation"{anchor.generation="wrong".into();}if case=="anchor_session"{anchor.pty.session_id="wrong".into();}if case=="writer"{anchor.pty.writer_registration="wrong".into();}
 let row=FeedInstance{pane_id:"p".into(),agent_id:"codex".into(),generation:Some("g".into()),session_id:Some("s".into()),anchor:if case=="weak" || case=="weak_then_valid" {None}else{Some(anchor)},projection:Some(()),screen_captured_at:Some(if case=="captured"{at+std::time::Duration::from_nanos(1)}else{at})};
 let frame:ObservationFrame<ObservationFeedValue,ObservationEdge>=ObservationFrame{epoch:"e".into(),revision:if case=="evicted"{75}else{14},gap:case=="gap",value:ObservationFeedValue{initialized:true,instances:vec![row]},_edge:std::marker::PhantomData};
 if case=="other_feed" { let mut other=Tracker::default();published(&mut other,&frame); } else { published(&mut tracker,&frame); }
 if case=="after_gap" { let g:ObservationFrame<ObservationFeedValue,ObservationEdge>=ObservationFrame{epoch:"e".into(),revision:15,gap:true,value:ObservationFeedValue{initialized:true,instances:vec![]},_edge:std::marker::PhantomData};published(&mut tracker,&g); }
 if case=="weak_then_valid" || case=="hot_then_slow" {
  let next=Candidate{slow:true,scan_seq:33,..candidate.clone()};tracker.stage_scan("p",Some(next),"e",14,false);
  let row=FeedInstance{pane_id:"p".into(),agent_id:"codex".into(),generation:Some("g".into()),session_id:Some("s".into()),anchor:Some(Anchor{pane_id:"p".into(),agent_id:"codex".into(),generation:"g".into(),pty:pty.clone()}),projection:Some(()),screen_captured_at:Some(at)};
  let next:ObservationFrame<ObservationFeedValue,ObservationEdge>=ObservationFrame{epoch:"e".into(),revision:15,gap:false,value:ObservationFeedValue{initialized:true,instances:vec![row]},_edge:std::marker::PhantomData};published(&mut tracker,&next);
 }
 let revision=if case=="evicted"{75}else if case=="dropped" || case=="weak_then_valid" || case=="hot_then_slow" {15}else{14};let guard=tracker;
 if let Some(p)=guard.proof(&candidate,"e",revision,10){println!("{} {} {} {} {} {}",p.epoch,p.revision,p.scan_seq,p.mode_at_scan,p.baseline_epoch,p.baseline_revision)}else{println!("none")}
}
`;
const dir=mkdtempSync(join(tmpdir(),'g2-slow-tracker-'));const sourcePath=join(dir,'tracker.rs'),binary=join(dir,'tracker');
try {writeFileSync(sourcePath,pre+logic+main);execFileSync('rustc',['--edition','2021',sourcePath,'-o',binary],{stdio:'pipe'});return {binary,close:()=>rmSync(dir,{recursive:true,force:true})};}
catch(error){rmSync(dir,{recursive:true,force:true});throw error;}
}
