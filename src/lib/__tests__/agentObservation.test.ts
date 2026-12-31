import { beforeEach, expect, it } from "vitest";
import { invokeMock } from "../../test/setup";
import { agentsObservationGet, agentsObservationSnapshot, changeAgentObservation, resumeAutomaticContinuation, type ObservationInstallStatus, type ObservationInstance } from "../agentObservation";
import { agentsInstall } from "../agents";
import { agentRuntimeConfigApplyUser } from "../tauri";
beforeEach(()=>invokeMock.mockResolvedValue(undefined));
it("感知管理传后端身份，revision 保持十进制字符串",async()=>{
 const status={agent_id:"codex",target_id:"t",revision:"9007199254740993"} as ObservationInstallStatus;
 await changeAgentObservation("enable",status);
 expect(invokeMock).toHaveBeenLastCalledWith("agents_observation_enable",{agentId:"codex",targetId:"t",expectedRevision:"9007199254740993"});
 await agentsObservationGet("codex");expect(invokeMock).toHaveBeenLastCalledWith("agents_observation_get",{agentId:"codex"});
 await agentsObservationSnapshot();expect(invokeMock).toHaveBeenLastCalledWith("agents_observation_snapshot",undefined);
});
it("安装默认不启用，显式 opt-in 仅随本次调用",async()=>{
 await agentsInstall("codex");expect(invokeMock).toHaveBeenLastCalledWith("agents_install",{agentId:"codex"});
 await agentsInstall("codex",true);expect(invokeMock).toHaveBeenLastCalledWith("agents_install",{agentId:"codex",enableObservation:true});
});
it("恢复携原实例及暂停版本，显式配置使用独立入口",async()=>{
 const instance={tab_id:"p",generation:"42:100",automation_scope:{scope_id:"scope",revision:"7"}} as ObservationInstance;
 await resumeAutomaticContinuation(instance);
 expect(invokeMock).toHaveBeenLastCalledWith("agent_automatic_continuation_resume",{scopeId:"scope",expectedRevision:"7",tabId:"p",expectedGeneration:"42:100"});
 await agentRuntimeConfigApplyUser("p","kimi-code",{thinking:"on"},"42:100");
 expect(invokeMock).toHaveBeenLastCalledWith("agent_runtime_config_apply_user",{tabId:"p",agentId:"kimi-code",changes:{thinking:"on"},expectedGeneration:"42:100"});
});
