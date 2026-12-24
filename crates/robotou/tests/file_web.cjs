// Invoked only by the ignored Rust fixture. stdout is a private control pipe.
'use strict';
const { chromium } = require('playwright-core');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const http = require('node:http');
const lines = require('node:readline').createInterface({input: process.stdin});
const input = lines[Symbol.asyncIterator]();
const [mode, lang] = process.argv.slice(2);
const output = process.env.ROBOTOU_BROWSER_EVIDENCE;
let stage = 'startup', browser, resources = 0, exposed = false;
const errors = [];
const server = http.createServer((req, res) => {
    if (req.url !== '/resource.js') return res.writeHead(404).end();
    resources++;
    if (req.headers.cookie || req.headers.authorization || req.headers.referer ||
        req.headers['x-robotou-token']) exposed = true;
    res.writeHead(200, {'Content-Type':'application/javascript'});
    res.end("document.body.dataset.resource='loaded'");
});
async function command(name) {
    process.stdout.write(name + '\n');
    assert.equal((await input.next()).value, 'ok');
}
async function record(page, name) {
    if (!output) return;
    await page.screenshot({path:path.join(output, mode + '-' + lang + '-' + name + '.png')});
}
async function editor(page) {
    const source = page.locator('#source-editor');
    const cdp = await page.context().newCDPSession(page);
    for (const [name,width,height] of [['wide',1200,800], ['narrow',420,720], ['short',820,360], ['zoom',640,440]]) {
        stage = name;
        await page.setViewportSize({width,height});
        if (name === 'zoom') {
            await cdp.send('Emulation.setPageScaleFactor', {pageScaleFactor:1.25});
            await page.waitForFunction(() => visualViewport.scale > 1.2);
        }
        await page.locator('#source-tab').click();
        await source.click();
        await page.keyboard.press('Control+End');
        await page.keyboard.type('!');
        await page.keyboard.press('Backspace');
        assert(await source.evaluate(e => e === document.activeElement));
        await record(page, name);
    }
    stage = 'conflicting editor change';
    await page.keyboard.press('Control+a');
    await page.keyboard.type('Browser edit');
    await page.keyboard.insertText(' 中文');
    await command('edit');
    const dialog = page.locator('#epoch-conflict-dialog');
    await dialog.waitFor();
    assert.equal(await page.locator('#epoch-conflict-draft').inputValue(), 'Browser edit 中文');
    await record(page, 'conflict');
    stage = 'defer';
    await page.keyboard.press('Escape');
    await dialog.waitFor({state:'hidden'});
    assert.equal(await source.inputValue(), 'Browser edit 中文');
    stage = 'review';
    await page.locator('#epoch-review-button').press('Enter');
    await dialog.waitFor();
    stage = 'reapply';
    await page.keyboard.press('Tab');
    await page.keyboard.press('Tab');
    assert.equal(await page.evaluate(() => document.activeElement.id), 'epoch-reapply-button');
    await page.keyboard.press('Enter');
    await dialog.waitFor({state:'hidden'});
    stage = 'restore draft';
    assert.equal(await source.inputValue(), 'Browser edit 中文');
    await page.waitForFunction(() => document.activeElement.id === 'source-editor');
    await page.keyboard.press('Control+s');
    stage = 'save';
    const state = value => page.locator('#save-status[data-state="' + value + '"]').waitFor();
    if (mode === 'remote') {
        await state('sending');
        await record(page, 'sending');
        await command('ack');
        await state('saved-host');
    } else await state('saved-local');
    await record(page, 'saved');
}

async function pdf(page, frame, url) {
    stage = 'native PDF range';
    assert.equal(await frame.getAttribute('sandbox'), null);
    const res = await fetch(url, {headers:{Range:'bytes=0-4'},signal:AbortSignal.timeout(3000)});
    assert.equal(res.status, 206);
    assert.equal(await res.text(), '%PDF-');
    stage = 'native PDF pixels';
    const color = async channel => {
        for (let attempt=0; attempt<15; attempt++) {
            const png = await frame.screenshot();
            const ok = await page.evaluate(async ([bytes, c]) => {
                const img = await createImageBitmap(new Blob([Uint8Array.from(atob(bytes), s => s.charCodeAt(0))],{type:'image/png'}));
                const canvas = new OffscreenCanvas(64,64).getContext('2d');
                canvas.drawImage(img,0,0,64,64);
                const data = canvas.getImageData(0,0,64,64).data;
                let count = 0;
                for (let i=0;i<data.length;i+=4) if(data[i+c]>220 && data[i+2-c]<40 && data[i+1]<40) count++;
                return count > 300;
            }, [png.toString('base64'),channel]);
            if (ok) return;
            await page.waitForTimeout(160);
        }
        await record(page,'missing');
        throw Error('native PDF color missing');
    };
    await color(0);
    await record(page, 'first');
    stage = 'native PDF seek';
    await frame.click();
    await page.keyboard.press('Control+End');
    await page.mouse.wheel(0,1800);
    await color(2);
    await record(page, 'second');
}

async function run() {
    await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
    process.stdout.write(String(server.address().port) + '\n');
    const launch = new URL((await input.next()).value);
    const token = launch.hash.slice('#token='.length);
    assert(token && launch.hostname === '127.0.0.1');
    stage = 'Chromium launch';
    browser = await chromium.launch({channel:'chromium',headless:true,timeout:15000,
        args:['--disable-background-networking','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']});
    const context = await browser.newContext({serviceWorkers:'block',locale:lang});
    // CDP request interception suppresses Chromium's native PDF plug-in.
    // Only the synthetic HTML document has a subresource outside its origin.
    if (mode === 'html') await context.route('**/*', route => {
        const u = new URL(route.request().url());
        if (u.protocol === 'http:' && u.hostname === '127.0.0.1') return route.continue();
        return route.abort();
    });
    const page = await context.newPage();
    page.setDefaultTimeout(6000);
    page.on('pageerror', () => errors.push('uncaught script error'));
    page.on('console', msg => {
        if (msg.text().includes(token)) exposed = true;
        if (msg.type() === 'error') {
            const kind = ['CORS','object-src','frame-src','default-src','style-src','Content Security Policy','X-Frame-Options','403','404','ERR_FAILED','ERR_BLOCKED','ERR_CONNECTION_REFUSED','favicon','Failed to load resource','Permissions policy','Unrecognized'].find(s => msg.text().includes(s));
            errors.push(kind || 'other');
            console.error('browser diagnostic', kind || 'other');
        }
    });
    page.on('request', req => {
        const url = new URL(req.url());
        const headers = req.headers();
        if (req.url().includes(token) || (headers.referer || '').includes(token) ||
            (url.origin !== launch.origin && headers['x-robotou-token'])) exposed = true;
    });
    stage = 'open';
    const shell = await page.goto(launch.href);
    assert(shell.headers()['content-security-policy'].includes("object-src 'none'"));
    const frame = page.locator('#preview-frame');
    await page.locator('#preview-frame[src]').waitFor({state:'attached'});
    assert.equal(new URL(page.url()).hash, '');
    assert.equal(await page.locator('html').getAttribute('lang'),lang);
    const url = new URL(await frame.getAttribute('src'));
    assert.notEqual(url.origin, launch.origin);
    assert(!url.href.includes(token));
    if (mode === 'html') {
        stage = 'content script';
        assert.equal(await frame.getAttribute('sandbox'), 'allow-scripts');
        const contents = page.frameLocator('#preview-frame');
        await contents.locator('body#isolated[data-access="denied"][data-resource="loaded"]').waitFor({state:'attached'});
        assert.equal(resources,1);
        stage = 'isolation';
        const forbidden = await fetch(launch.origin+'/api/document',{headers:{Origin:url.origin},signal:AbortSignal.timeout(3000)});
        assert.equal(forbidden.status,403);
        const rejected = await fetch(launch.origin+'/api/heartbeat',{method:'POST',headers:{Origin:url.origin},signal:AbortSignal.timeout(3000)});
        assert.equal(rejected.status,403);
        const contentsResponse = await fetch(url,{signal:AbortSignal.timeout(3000)});
        const policy = contentsResponse.headers.get('content-security-policy');
        assert(policy.includes('sandbox allow-scripts') && policy.includes('http: https:'));
        assert(!(await contentsResponse.text()).includes(token));
        const missing = new URL(url);
        missing.pathname += '-unknown';
        assert(!(await fetch(missing,{signal:AbortSignal.timeout(3000)})).ok);
        await record(page,'isolated');
    } else if (mode === 'pdf') await pdf(page,frame,url);
    else await editor(page);
    stage = 'close';
    assert(!exposed);
    await command('stop');
    const revoked = await fetch(launch.origin+'/api/document',{
        headers:{'X-Robotou-Token':token},signal:AbortSignal.timeout(3000)
    }).then(r=>[401,403,404,410].includes(r.status),e=>e.name==='TypeError');
    assert(revoked);
    const dead = await fetch(url,{signal:AbortSignal.timeout(3000)}).then(r=>!r.ok,e=>e.name==='TypeError');
    assert(dead);
    assert(!exposed);
    await context.close();
    if (output) fs.writeFileSync(path.join(output,mode+'-'+lang+'.json'),JSON.stringify({
        mode, lang, chromium:browser.version(), node:process.version, errors, resources
    }));
    if (errors.includes('uncaught script error')) throw Error('script error');
}
const watchdog = setTimeout(() => process.exit(2), 75000);
run().catch(async e => {
    // Never emit raw browser errors, URLs, fragments or page content.
    console.error(mode,lang,stage,e.name);
    process.exitCode=1;
}).finally(async () => {
    if (browser) await browser.close();
    server.closeAllConnections();
    server.close();
    lines.close();
    process.stdin.destroy();
    clearTimeout(watchdog);
});
