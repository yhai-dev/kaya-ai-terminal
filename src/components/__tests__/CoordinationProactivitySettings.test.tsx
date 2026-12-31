import { render,screen,fireEvent } from "@testing-library/react";
import { beforeEach,describe,it,expect } from "vitest";
import { CoordinationProactivitySettings } from "../CoordinationProactivitySettings";
import { invokeMock } from "../../test/setup";
import { useStore } from "../../lib/store";
import type { ProactivityPolicy } from "../../lib/coordinationProactivityTypes";
let policy:ProactivityPolicy;
beforeEach(()=>{
  policy={revision:0,mode:"observe",rules:[],policy_version:"v1",stall_after_ms:900000,watchdog_enabled:false,watchdog_cooldown_ms:900000};
  useStore.setState({messages:[]});
  invokeMock.mockImplementation(async(cmd,args)=>{
    if(cmd==="coordination_proactivity_get")return structuredClone(policy);
    if(cmd==="coordination_cutover_status")return {
      snapshot:{authority:"legacy",writer_epoch:0,tombstone:false},
      direction:null,legacy_gate_version:null,coordination_writes:false,reverse_ready:false,reverse_checkpoint:null,
    };
    if(cmd==="coordination_external_source_list"||cmd==="coordination_stall_state"||cmd==="coordination_proactivity_observations_list")return [];
    if(cmd==="coordination_proactivity_set"){
      const input=(args as {args:{expected_revision:number;mode:ProactivityPolicy["mode"];watchdog_enabled:boolean}}).args;
      if(input.expected_revision!==policy.revision)throw new Error("work_revision_conflict");
      policy={...policy,...input,revision:policy.revision+1};return structuredClone(policy);
    }
  });
});
describe("controlled proactivity settings",()=>{
  it("策略页保留迁移入口，规则、项目、观察记录仅在工具页读取",async()=>{
    render(<CoordinationProactivitySettings />);
    await screen.findByLabelText("主动模式");
    expect(await screen.findByRole("button",{name:"迁移任务队列"})).toBeInTheDocument();
    expect(screen.getByRole("button",{name:"管理规则"})).toBeInTheDocument();
    expect(screen.queryByRole("button",{name:"新增规则"})).toBeNull();
    expect(invokeMock.mock.calls.filter(([cmd])=>
      /external_source|proactivity_projects|observations_list|cutover_begin|cutover_import|project_access_set/.test(cmd),
    )).toEqual([]);
  });
  it("默认observe，保留停滞阈值且不显示独立分析",async()=>{
    render(<CoordinationProactivitySettings />);
    expect(await screen.findByLabelText("主动模式")).toHaveValue("observe");
    expect(screen.queryByLabelText("启用独立停滞分析")).toBeNull();
    expect(screen.getByLabelText("无语义进展阈值（分钟）")).toHaveValue(15);
    expect(invokeMock.mock.calls.map(c=>c[0])).not.toContain("llm_chat");
    expect(useStore.getState().messages).toEqual([]);
  });
  it("旧策略界面写入被拒绝，不把失败显示为auto",async()=>{
    render(<CoordinationProactivitySettings />);
    const mode=await screen.findByLabelText("主动模式");policy.revision=1;
    fireEvent.change(mode,{target:{value:"auto"}});
    await screen.findByRole("alert");expect(mode).toHaveValue("observe");
  });
});
