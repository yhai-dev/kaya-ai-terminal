import {test} from 'node:test';
import assert from 'node:assert/strict';
import {mkdtempSync,writeFileSync,rmSync} from 'node:fs';
import {join} from 'node:path';
import {tmpdir} from 'node:os';
import {resolveInstallRoots} from './dev-verify-sandbox.mjs';

test('安装路径解析子进程只收到 PATH，不继承调用者凭据',async()=>{
 const dir=mkdtempSync(join(tmpdir(),'verify-env-'));
 const fake=join(dir,'python');
 writeFileSync(fake,'#!/usr/bin/python3\nimport json,os\nprint(json.dumps({"roots":["/leaked" if "KAYA_FAKE_SECRET" in os.environ else "/clean"]}))\n',{mode:0o700});
 const old=process.env.KAYA_FAKE_SECRET;process.env.KAYA_FAKE_SECRET='synthetic';
 try {assert.deepEqual(await resolveInstallRoots({python3:fake}),['/clean']);}
 finally {if(old===undefined)delete process.env.KAYA_FAKE_SECRET;else process.env.KAYA_FAKE_SECRET=old;rmSync(dir,{recursive:true,force:true});}
});
