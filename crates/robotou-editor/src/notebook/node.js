// Trusted local code only. A vm context keeps declarations across cells,
// it does not restrict the privileges of the Node.js process.
const vm = require('node:vm');
const {format, inspect} = require('node:util');
const readline = require('node:readline');
const {createRequire} = require('node:module');
const {resolve} = require('node:path');
const input = readline.createInterface({input: process.stdin, crlfDelay: Infinity});
const scope = vm.createContext({
    require: createRequire(resolve('notebook.cjs')),
    setTimeout, clearTimeout, Buffer, URL, fetch: globalThis.fetch
});

async function execute(source, count) {
    let remaining = 512 * 1024;
    const outputs = [];
    function stream(name, args) {
        if (remaining <= 0) return;
        const text = (format(...args) + '\n').slice(0, remaining);
        remaining -= text.length;
        const last = outputs.at(-1);
        if (last?.name === name) last.text += text;
        else if (outputs.length < 1024) outputs.push({output_type: 'stream', name, text});
        else remaining = 0;
    }
    const log = (...args) => stream('stdout', args);
    const error = (...args) => stream('stderr', args);
    scope.console = {log, info:log, warn:error, error, debug:log};
    try {
        const script = new vm.Script(source, {filename: 'cell-' + count + '.js'});
        const value = await script.runInContext(scope);
        if (value !== undefined && remaining && !source.trimEnd().endsWith(';')) {
            const text = inspect(value, {colors:false, maxStringLength:remaining}).slice(0,remaining);
            remaining -= text.length;
            outputs.push({output_type:'execute_result', execution_count:count,
                          metadata:{}, data:{'text/plain':text}});
            scope._ = value;
        }
    } catch (e) {
        outputs.push({output_type:'error', ename:String(e?.name || 'Error').slice(0,256),
                      evalue:String(e?.message ?? e).slice(0,4096),
                      traceback:[String(e?.stack || e).slice(0,32768)]});
    }
    if (!remaining) outputs.push({output_type:'stream',name:'stderr',text:'[… output truncated …]'});
    return {execution_count:count, outputs};
}

(async () => {
    let count = 0;
    for await (const line of input) {
        const reply = await execute(JSON.parse(line), ++count);
        process.stdout.write(JSON.stringify(reply) + '\n');
    }
})();
