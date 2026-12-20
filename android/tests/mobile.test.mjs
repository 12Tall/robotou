import {test} from 'node:test';
import assert from 'node:assert/strict';
import {existsSync} from 'node:fs';
import path from 'node:path';
import {chromium} from 'playwright-core';

async function phone(t, locale, width) {
  const browser = await chromium.launch({executablePath:process.env.CHROME});
  t.after(()=>browser.close());
  const page = await browser.newPage({locale,viewport:{width,height:700},hasTouch:true,isMobile:true});
  const errors = [];
  page.on('pageerror', e=> errors.push(e.message));
  t.after(()=>assert.deepEqual(errors,[]));
  await page.route('**/*',route=>{
    const file = path.basename(route.request().url());
    const src = ['app/src/main/assets','app/build/terminalAssets'].map(dir=>path.resolve(dir,file)).find(existsSync);
    return src ? route.fulfill({path:src}) : route.abort();
  });
  await page.addInitScript(()=>{
    window.trace = [];
    window.addEventListener('load',()=>{
      const channel = new MessageChannel();
      channel.port1.onmessage = e=>{
        const msg = JSON.parse(e.data);
        window.trace.push(msg);
        if (msg.action==='open') {
          if (msg.mode==='robotou') window.reply('selected',msg.id,msg.remote||'desktop-'+msg.id);
          window.reply('state',msg.id,'online');
          window.reply('output',msg.id,btoa('robotou $ '));
        }
      };
      window.reply=(...args)=>channel.port1.postMessage(JSON.stringify(args));
      window.postMessage('ready',location.origin,[channel.port2]);
    });
  });
  await page.goto('https://appassets.androidplatform.net/index.html');
  await page.waitForFunction(()=>!!port);
  return page;
}
async function save(page) {
  await page.locator('#first').tap();
  await page.fill('[name=host]','demo.example.com');
  await page.fill('[name=user]','dev');
  await page.fill('[name=name]','Lab');
  await page.fill('[name=port]','65536');
  await page.click('footer .primary');
  assert.equal(await page.evaluate(()=>document.activeElement.name),'port');
  assert.equal(await page.inputValue('[name=user]'),'dev');
  await page.fill('[name=port]','2222');
  await page.keyboard.press('Control+s');
  assert.equal(await page.locator('#hosts .row').count(),1);
}
async function snapshot(page,name) {
  if (process.env.SHOTS) await page.screenshot({path:path.join(process.env.SHOTS,name+'.png')});
}
test('narrow phone, reconnect, special keys, detach and resume after app restart',async t=>{
  const page=await phone(t,'zh-CN',360);
  await snapshot(page,'empty');
  await save(page);
  await page.tap('#hosts button:first-child');
  await page.waitForFunction(()=>trace.some(x=>x.action==='ack'));
  const open = await page.evaluate(()=>trace.find(x=>x.action==='open'));
  assert.equal(open.mode,'robotou');
  assert.equal(open.resume,false);
  await page.tap('#ctrl');
  await page.keyboard.press('c');
  await page.getByText('↑',{exact:true}).tap();
  await page.waitForFunction(()=>trace.filter(x=>x.action==='data').length>=2);
  assert.deepEqual(await page.evaluate(()=>trace.filter(x=>x.action==='data').map(x=>x.data)),['\x03','\x1b[A']);
  await snapshot(page,'shell');
  await page.setViewportSize({width:700,height:290});
  await page.waitForFunction(cols=>trace.some(x=>x.action==='size' && x.cols>cols),open.cols);
  await page.tap('#back');
  await page.setViewportSize({width:360,height:700});
  await snapshot(page,'hosts');
  await page.tap('#hosts button:first-child');
  await page.waitForFunction(()=>trace.filter(x=>x.action==='ack').length===2);
  await page.tap('#switch');
  await page.locator('#options button').nth(1).click();
  await page.keyboard.press('x');
  await page.waitForFunction(()=>trace.some(x=>x.data==='x'));
  assert.equal(await page.evaluate(()=>trace.find(x=>x.data==='x').id),open.id);
  await page.tap('#more');
  await page.click('#options .danger');
  await page.click('#options .danger');
  await page.waitForFunction(()=>trace.some(x=>x.action==='detach'));
  assert.equal(await page.locator('#sessions .row').count(),2);
  const state = await page.evaluate(()=>localStorage.getItem('robotou.v1'));
  assert.ok(!state.includes('robotou $'));
  await page.reload();
  await page.waitForFunction(()=>!!port);
  await page.locator('#sessions .row').last().locator('button').first().tap();
  await page.waitForFunction(()=>trace.some(x=>x.action==='ack'));
  assert.deepEqual(await page.evaluate(()=>trace.filter(x=>x.action==='open').map(x=>[x.id,x.resume,x.remote])),[[open.id,true,'desktop-'+open.id]]);
  assert.equal(await page.evaluate(()=>trace.some(x=>x.action==='data')),false);
  await page.evaluate(id=>reply('state',id,'missing'),open.id);
  await page.waitForSelector('#retry');
  assert.match(await page.textContent('#notice'),/找不到原会话/);
});
test('English, cancel, search, plain SSH and no automatic fallback',async t=>{
  const page=await phone(t,'en-US',320);
  await page.keyboard.press('n');
  await page.keyboard.press('Escape');
  assert.equal(await page.locator('dialog[open]').count(),0);
  await save(page);
  await page.keyboard.press('Control+f');
  await page.keyboard.type('none');
  await page.getByText('Clear search').click();
  await page.tap('#hosts .icon');
  await page.getByRole('button',{name:'Edit host',exact:true}).click();
  await page.selectOption('[name=mode]','tmux');
  await page.click('footer .primary');
  await page.click('#hosts button:first-child');
  await page.waitForFunction(()=>trace.some(x=>x.action==='ack'));
  await page.evaluate(()=>reply('state',trace.find(x=>x.action==='open').id,'noTmux'));
  await page.waitForSelector('#retry');
  assert.match(await page.textContent('#notice'),/tmux unavailable/);
  await page.tap('#back');
  await page.tap('#hosts .icon');
  await page.getByRole('button',{name:'Edit host',exact:true}).click();
  await page.selectOption('[name=mode]','plain');
  await snapshot(page,'edit');
  await page.click('footer .primary');
  await page.tap('#hosts button:first-child');
  await page.waitForFunction(()=>trace.filter(x=>x.action==='open').length===2);
  assert.deepEqual(await page.evaluate(()=>trace.filter(x=>x.action==='open').map(x=>x.mode)),['tmux','plain']);
  await page.reload();
  assert.equal(await page.locator('#sessions .row').count(),0);
});
test('v0.1 records keep tmux while new sessions default to robotou',async t=>{
  const page=await phone(t,'zh-CN',390);
  await page.evaluate(()=>localStorage.setItem('robotou.v1',JSON.stringify({
    hosts:[{id:'a',host:'box',user:'me',port:22,keep:true}],
    sessions:[{id:'1'.repeat(32),hostId:'a',keep:true,started:true}]
  })));
  await page.reload();
  await page.waitForFunction(()=>!!port);
  await page.tap('#sessions button:first-child');
  await page.waitForFunction(()=>trace.some(x=>x.action==='ack'));
  await page.tap('#back');
  await page.tap('#hosts button:first-child');
  await page.waitForFunction(()=>trace.filter(x=>x.action==='ack').length===2);
  assert.deepEqual(await page.evaluate(()=>trace.filter(x=>x.action==='open').map(x=>[x.mode,x.resume])),
     [['tmux',true],['robotou',false]]);
});

test('release hidden offline terminals, retain live tabs and resume the same shell',async t=>{
  const page=await phone(t,'en-US',360);
  await save(page);
  await page.tap('#hosts button:first-child');
  await page.waitForFunction(()=>trace.some(x=>x.action==='ack'));
  const first = await page.evaluate(()=>current.id);
  await page.tap('#back');
  await page.tap('#hosts button:first-child');
  await page.waitForFunction(()=>trace.filter(x=>x.action==='ack').length===2);
  assert.equal(await page.locator('#panes .pane').count(),2);
  await page.evaluate(id=>reply('state',id,'offline'),first);
  await page.waitForFunction(()=>sessions.filter(s=>s.term).length===1);
  assert.deepEqual(await page.evaluate(()=>sessions.filter(s=>s.fit||s.term||s.pane).map(s=>s===current)),[true]);
  await page.evaluate(()=>{for(let i=0;i<20;i++)fit(current);});
  await page.evaluate(()=>reply('state',current.id,'offline'));
  await page.waitForSelector('#retry');
  assert.equal(await page.locator('#panes .pane').count(),1);
  await page.tap('#back');
  assert.equal(await page.locator('#panes .pane').count(),0);
  assert.equal(await page.locator('#sessions .row').count(),2);
  await page.locator('#sessions .row').last().locator('button').first().tap();
  await page.waitForFunction(()=>trace.filter(x=>x.action==='ack').length===3);
  assert.deepEqual(await page.evaluate(()=>[current.id,current.remote,current.state]),[first,'desktop-'+first,'online']);
  assert.equal(await page.evaluate(()=>trace.filter(x=>x.action==='size').length),3);
  assert.equal(await page.evaluate(()=>trace.filter(x=>x.action==='data').length),0);
});

test('both WebView decoders preserve arbitrary bytes at SSH chunk boundaries',async t=>{
  const page=await phone(t,'zh-CN',360);
  assert.equal(await page.evaluate(()=>{
    const encoded=btoa(String.fromCharCode(...Array.from({length:8192},(_,i)=>i&255)));
    const check=()=>{const bytes=terminalBytes(encoded);return bytes.length===8192&&bytes.every((v,i)=>v===(i&255));};
    const fast=check();
    Object.defineProperty(Uint8Array,'fromBase64',{value:undefined});
    return fast&&check();
  }),true);
});
