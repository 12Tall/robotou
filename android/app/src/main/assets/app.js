'use strict';
const $ = selector => document.querySelector(selector);
const zh = navigator.language.toLowerCase().startsWith('zh');
document.documentElement.lang = zh ? 'zh-CN' : 'en';
const t = (cn, en) => zh ? cn : en;
const strings = {
  online:t('已连接','Connected'), offline:t('连接已断开','Disconnected'),
  connecting:t('正在连接…','Connecting…'), cancelled:t('已取消连接','Cancelled'),
  authFailed:t('认证失败，请核对用户和凭据','Authentication failed. Check the user and credentials.'),
  invalidKey:t('无法读取私钥，请检查格式和口令','Check the private key format and passphrase.'),
  changed:t('主机指纹已变化，连接已阻止。请联系管理员核实。','Host key changed. Connection blocked. Verify with the administrator.'),
  untrusted:t('未信任此主机','Host not trusted'), algorithm:t('没有兼容的 SSH 算法','No compatible SSH algorithms'),
  noTmux:t('未找到 tmux。请先在远端安装，或编辑主机使用普通 SSH。','tmux unavailable. Install it on the host or edit the host to use plain SSH.'),
  installing:t('正在通过 SSH 安装 robotou…','Installing robotou over SSH…'),
  probeFailed:t('无法检测远端 robotou，请检查版本和 SSH 命令权限。','Check the remote robotou version and SSH command permissions.'),
  installFailed:t('安装未完成，请检查目录权限、磁盘空间、tar 和 sha256sum。','Install failed. Check permissions, storage, tar and sha256sum.'),
  unsupported:t('此主机暂不支持自动安装，请改用普通 SSH。','Automatic setup unavailable. Select plain SSH for this host.'),
  missing:t('找不到原会话，未新建终端。','Original session unavailable. No new shell was started.'),
  busy:t('连接数已达上限，请先断开一个会话','Disconnect a session first.'),
  forgot:t('已忘记主机指纹','Trusted key removed'), emptyClip:t('剪贴板没有文本','No clipboard text'),
  largeClip:t('粘贴内容过长','Clipboard text is too large')
};
const icons = {
  plus:'M12 4v16M4 12h16', close:'M5 5l14 14M19 5L5 19',
  tabs:'M8 8h13v13H8zM16 5V3H3v13h2', back:'M20 12H4m7-7-7 7 7 7',
  search:'M18 10a8 8 0 1 1-16 0 8 8 0 1 1 16 0M16 16l6 6',
  more:'M5 12h.1m6.9 0h.1m6.9 0h.1',
  host:'M3 4h18v7H3zM3 14h18v6H3zM6 7.5h.5M6 17h.5',
  terminal:'M4 5l7 7-7 7M12 19h8',
  help:'M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0M9 9a3 3 0 1 1 4.6 2.5c-1.3.9-1.6 1-1.6 2.5M12 17h.1'
};
function icon(name) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg','svg');
  const path = document.createElementNS(svg.namespaceURI,'path');
  svg.setAttribute('viewBox','0 0 24 24');
  svg.setAttribute('aria-hidden','true');
  path.setAttribute('d',icons[name]);
  path.setAttribute('fill','none');
  path.setAttribute('stroke','currentColor');
  path.setAttribute('stroke-linecap','round');
  path.setAttribute('stroke-linejoin','round');
  path.setAttribute('stroke-width',name === 'more' ? 3.6 : 1.8);
  svg.append(path);
  return svg;
}
function element(tag, text, cls) {
  const node = document.createElement(tag);
  if (text) node.textContent = text;
  if (cls) node.className = cls;
  return node;
}
function button(label, action, cls) {
  const b = element('button',label,cls);
  b.onclick = action;
  return b;
}
const newHost = t('添加主机','Add host'), closeLabel = t('关闭','Close');
const cancel = t('取消','Cancel'), remove = t('删除主机','Delete host');
const options = t('更多操作','More actions'), resume = t('接回会话','Resume');
const newSession = t('新建会话','New session'), save = t('保存','Save');
const detach = t('断开连接','Disconnect'), switcher = t('切换会话','Switch sessions');
const help = t('快捷键与帮助','Shortcuts & help'), editHost = t('编辑主机','Edit host');
const forgetSession = t('移除记录','Remove from list');
const labels = {add:newHost, help, more:options, back:t('返回主机','Back to hosts'), switch:switcher};
for (const item of document.querySelectorAll('[data-icon]')) {
  item.append(icon(item.dataset.icon));
  if (item.tagName === 'BUTTON') item.setAttribute('aria-label',labels[item.id] || closeLabel);
}
const sheet = $('#sheet'), form = $('#edit'), fields = form.elements, actions = $('#actions');
const query = $('#query'), home = $('#home'), shell = $('#shell');
$('h1').textContent = t('主机','Hosts');
$('#recent h2').textContent = t('会话','Sessions');
$('#saved h2').textContent = t('已保存的主机','Saved hosts');
$('#empty h3').textContent = t('连接第一台主机','Connect your first host');
$('#empty p').textContent = t('直连 SSH 服务器，断线后接回原来的终端。','Connect over SSH and resume your tasks after a disconnect.');
$('#first').textContent = newHost;
query.placeholder = t('搜索主机、用户或地址','Search hosts, users or addresses');
query.setAttribute('aria-label',query.placeholder);
const fieldLabels = [t('主机地址','Hostname or IP'),t('用户名','Username'),t('端口','Port'),
  t('显示名称（可选）','Display name (optional)'),t('认证方式','Authentication'),t('终端模式','Terminal mode')];
form.querySelectorAll('label span').forEach((n,i) => n.textContent = fieldLabels[i]);
fields.auth.options[0].textContent = t('密码 · 每次输入','Password · ask each time');
fields.auth.options[1].textContent = t('私钥 · 每次选择文件','Private key · choose a file each time');
fields.mode.options[0].textContent = t('robotou · 断线保留（推荐）','robotou · persistent (default)');
fields.mode.options[1].textContent = t('tmux · 兼容模式','tmux · compatibility');
fields.mode.options[2].textContent = t('普通 SSH · 断线不保留','Plain SSH · temporary');
$('footer .close').textContent = cancel;
$('footer .primary').textContent = save;
document.querySelectorAll('.close').forEach(b => b.onclick = () => b.closest('dialog').close());
function menu(title, description, items) {
  $('#actions h3').textContent = title;
  $('#actions p').textContent = description;
  $('#options').replaceChildren(...items.map(([label,fn,cls]) => button(label, () => {
    actions.close();
    fn();
  },cls)));
  actions.showModal();
}
function confirmAction(label, message, accept) {
  menu(label,message,[[cancel,()=>{}],[label,accept,'danger']]);
}
let toastTimer;
function toast(text) {
  $('#toast').textContent = text;
  $('#toast').hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => $('#toast').hidden = true, 3000);
}
const uuid = () => Array.from(crypto.getRandomValues(new Uint8Array(16)), b=>b.toString(16).padStart(2,'0')).join('');
const saved = JSON.parse(localStorage.getItem('robotou.v1') || '{"hosts":[],"sessions":[]}');
// v0.1 had a single keep flag. Old records always belong to tmux.
let hosts = saved.hosts.map(h=>({...h, mode:h.mode || (h.keep?'robotou':'plain')}));
let sessions = saved.sessions.map(s=>({...s,mode:s.mode||'tmux',state:'offline'}));
const modeName = s => s.mode==='plain'?'SSH':s.mode;
const remoteName = s => s.mode==='robotou' ? s.remote : 'robotou-'+s.id;
let port, editing, current;
function persist() {
  // No credentials, command text, terminal output or live sockets in storage.
  const records = sessions.filter(s=>s.keep && s.started).map(({id,hostId,keep,started,mode,remote})=>({id,hostId,keep,started,mode,remote}));
  localStorage.setItem('robotou.v1', JSON.stringify({hosts,sessions:records}));
}
const hostFor = s => hosts.find(h => h.id === s.hostId);
const titleFor = h => h.name || h.host;
const address = h => h.user+'@'+h.host+(h.port===22 ? '' : ':'+h.port);
const nameFor = s => s.mode==='robotou' && s.remote && !s.remote.startsWith('robotou-phone-')
  ? s.remote : titleFor(hostFor(s))+' · '+(s.remote||s.id).slice(-5);
const connected = s => ['online','connecting','installing'].includes(s.state);
function send(action, id, values={}) {
  if (!port) return false;
  port.postMessage(JSON.stringify({action,id,...values}));
  return true;
}
function row(name,description,kind,open,more,status='',id='') {
  const box = element('div',null,'row');
  box.dataset.id=id;
  const mark = element('span',null,'mark '+status);
  mark.append(icon(kind));
  const body = element('div',null,'name');
  body.append(element('b',name),element('small',description));
  const go = button(null,open), extra = button(null,more,'icon');
  go.append(mark,body);
  extra.setAttribute('aria-label',options+' · '+name);
  extra.append(icon('more'));
  box.append(go,extra);
  return box;
}
function render() {
  const filter = query.value.trim().toLowerCase();
  const match = h => (titleFor(h)+' '+address(h)).toLowerCase().includes(filter);
  const found = hosts.filter(match), visible = sessions.filter(s=>match(hostFor(s)));
  $('#recent').hidden = !visible.length;
  $('#saved').hidden = !hosts.length;
  $('#search').hidden = !hosts.length;
  $('#empty').hidden = !!hosts.length;
  $('#sessions').replaceChildren(...visible.map(s => row(nameFor(s),
    (s.state==='offline' && s.keep ? resume : strings[s.state])+' · '+address(hostFor(s)),
    'terminal',()=>openTab(s),()=>sessionMenu(s),s.state==='online'?'live':'resume')));
  $('#hosts').replaceChildren(...found.map(h => row(titleFor(h),
    address(h)+'  ·  '+modeName(h),'host',()=>start(h),()=>hostMenu(h),'',h.id)));
  if (!found.length && hosts.length) $('#hosts').append(button(t('清除搜索','Clear search'),()=>{query.value='';render();}));
}
function showHint() {
  $('#hint').textContent = fields.mode.value==='robotou'
    ? t('可接回电脑终端。远端缺少 robotou 时，确认后安装，无需 tmux。','Resume desktop shells. If robotou is missing, approve setup on the host. No tmux needed.')
    : fields.mode.value==='tmux'
    ? t('需要远端安装 tmux。断线后任务继续，重新登录可接回。','Requires tmux on the host. Sign in again to resume a running task.')
    : t('普通 SSH 断线时任务可能结束，无法接回。','Plain SSH. Tasks may end on disconnect and cannot be resumed.');
}
fields.mode.onchange = showHint;
function edit(h) {
  form.reset();
  editing = h;
  $('#error').textContent = '';
  $('#edit h3').textContent = h ? editHost : newHost;
  if (h) {
    for (const field of ['host','user','name','port']) fields[field].value = h[field];
    fields.auth.value = h.key ? 'key' : 'password';
    fields.mode.value = h.mode;
  }
  showHint();
  sheet.showModal();
  fields.host.focus();
}
function hostMenu(h) {
  const linked = () => sessions.some(s=>s.hostId===h.id);
  const warn = () => toast(t('请先处理这台主机的会话记录','Remove this host’s session records first.'));
  menu(titleFor(h),address(h),[
    [newSession,()=>start(h)],[editHost,()=>edit(h)],
    [t('忘记主机指纹','Forget host key'),()=>send('forget',h.id,{host:h.host,port:h.port})],
    [remove,()=>linked()?warn():confirmAction(remove,address(h),()=>{
      hosts = hosts.filter(item=>item!==h); persist();render();
    }),'danger']]);
}
function invalid(field, message) {
  $('#error').textContent = message;
  field.focus();
}
form.onsubmit = e => {
  e.preventDefault();
  if (!sheet.open) return;
  const h = {id:editing?.id || uuid(),host:fields.host.value.trim(),user:fields.user.value.trim(),
    port:Number(fields.port.value),name:fields.name.value.trim(),key:fields.auth.value==='key',mode:fields.mode.value};
  if (!/^[a-zA-Z0-9_.:%][a-zA-Z0-9_.:%-]*$/.test(h.host)) return invalid(fields.host,t('请输入主机名或 IP 地址','Enter a hostname or IP address.'));
  if (!h.user || /[\x00-\x1f\x7f]/.test(h.user)) return invalid(fields.user,t('请输入用户名','Enter a username.'));
  if (!/^\d+$/.test(fields.port.value) || h.port<1 || h.port>65535) return invalid(fields.port,t('端口范围为 1–65535','Port must be 1–65535.'));
  if (editing && sessions.some(s=>s.hostId===h.id) && ['host','port','user'].some(k=>editing[k]!==h[k]))
    return invalid(fields.host,t('有会话记录时请另建主机，以免接错会话。','Create a separate host while sessions are saved.'));
  if (editing) Object.assign(editing,h);
  else hosts.unshift(h);
  persist();sheet.close();query.value='';render();
};
query.oninput = render;
$('#add').onclick = $('#first').onclick = () => edit(null);

let ctrl = false;
function resetCtrl(on=false) {
  ctrl = on;
  $('#ctrl').classList.toggle('active',on);
  $('#ctrl').setAttribute('aria-pressed',String(on));
}
function fit(s) {
  if (s !== current || !s.pane.clientHeight) return;
  s.fit.fit();
  const {cols,rows}=s.term;
  if (s.state==='online' && (s.cols!==cols || s.rows!==rows)) {
    send('size',s.id,{cols,rows});
    s.cols=cols;s.rows=rows;
  }
}
function mount(s) {
  s.pane = element('div',null,'pane');
  $('#panes').append(s.pane);
  s.term = new Terminal({fontSize:Number(localStorage.getItem('font'))||14,
    fontFamily:'monospace',scrollback:1000,cursorBlink:true,allowProposedApi:false,
    theme:{background:'#090e14',foreground:'#dfe8ee',cursor:'#ffad70',green:'#7de1bf',blue:'#8fc0ff'}});
  s.fit = new FitAddon.FitAddon();
  s.term.loadAddon(s.fit);
  s.term.open(s.pane);
  // Ignore remote clipboard control sequences. Clipboard access requires a local action.
  s.term.parser.registerOscHandler(52,()=>true);
  s.term.onData(data=>{
    if (s.state!=='online') return;
    if (ctrl && s===current && data.length===1) {
      const code = data.toUpperCase().charCodeAt(0);
      if (code>=64 && code<=95) data=String.fromCharCode(code-64);
      else if (code===32) data='\0';
      resetCtrl();
    }
    send('data',s.id,{data});
  });
  s.term.attachCustomKeyEventHandler(e=>{
    if (e.ctrlKey && e.shiftKey && ['KeyV','KeyC'].includes(e.code)) {
      if (e.type==='keydown') e.code==='KeyV'?paste():copy();
      e.preventDefault();
      return false;
    }
    return true;
  });
  s.pane.addEventListener('paste',e=>{e.preventDefault();e.stopPropagation();paste();},true);
  let scale;
  const distance = ts => Math.hypot(ts[0].clientX-ts[1].clientX,ts[0].clientY-ts[1].clientY);
  s.pane.addEventListener('touchstart',e=>{
    if (e.touches.length===2) scale=s.term.options.fontSize/distance(e.touches);
  });
  s.pane.addEventListener('touchmove',e=>{
    if (e.touches.length!==2 || !scale) return;
    e.preventDefault();
    const size = Math.min(26,Math.max(9,Math.round(distance(e.touches)*scale)));
    if (s.term.options.fontSize!==size) {
      s.term.options.fontSize=size;localStorage.setItem('font',size);fit(s);
    }
  },{passive:false});
}
function updateShell() {
  const s = current;
  if (!s) return;
  $('#caption strong').textContent = nameFor(s);
  $('#caption small').textContent = modeName(s)+' · '+address(hostFor(s));
  $('#caption small').className = s.state==='online'?'live':'';
  $('#notice').hidden = s.state==='online';
  $('#notice span').textContent = s.state==='offline' && s.keep && s.started
    ? t('连接已断开。重新登录以接回原会话。','Disconnected. Sign in to resume the same session.')
    : strings[s.state] || strings.offline;
  $('#retry').hidden = connected(s);
  $('#retry').textContent = s.keep && s.started ? resume : t('连接','Connect');
}
function openTab(s) {
  if (current && current!==s) hideTerminal(current);
  home.hidden=true;shell.hidden=false;current=s;
  if (!s.term) mount(s);
  s.pane.hidden=false;
  resetCtrl();updateShell();fit(s);
  if (s.state==='online') s.term.focus();
  else if (s.state==='offline') connect(s);
}
function start(h) {
  if (sessions.filter(connected).length>=8) return toast(strings.busy);
  const s={id:uuid(),hostId:h.id,mode:h.mode,keep:h.mode!=='plain',state:'offline',started:false};
  sessions.unshift(s);
  openTab(s);
}
function connect(s) {
  if (connected(s)) return;
  if (!port) return toast(t('正在初始化，请重试','Starting up. Try again.'));
  const h = hostFor(s);
  s.resuming=s.keep && s.started;
  s.state='connecting';updateShell();
  // Replace the parser on reconnect so pending output cannot cross transports.
  if (s.attempted) { dispose(s); mount(s); fit(s); }
  s.attempted=true;
  send('open',s.id,{host:h.host,user:h.user,key:h.key,port:h.port,mode:s.mode,remote:s.remote,
    resume:s.resuming,cols:s.term.cols,rows:s.term.rows});
}
function dispose(s) {
  s.term?.dispose();
  s.pane?.remove();
  s.term=null;s.pane=null;s.fit=null;
  s.attempted=false;
  s.cols=s.rows=0;
}
function hideTerminal(s) {
  s.term.blur();
  s.pane.hidden=true;
  // A detached session resumes from the server's snapshot. Keep its identity
  // without retaining the parser, DOM, FitAddon or local scrollback.
  if (!connected(s)) dispose(s);
}
function library() {
  if (current) {
    hideTerminal(current);
    if (!connected(current) && (!current.started || !current.keep)) {
      sessions=sessions.filter(s=>s!==current);
    }
  }
  current=null;shell.hidden=true;home.hidden=false;render();
}
function removeSession(s) {
  if (current===s) library();
  sessions=sessions.filter(item=>item!==s);
  dispose(s);persist();render();
}
function disconnect(s) {
  const message = s.keep
    ? t('断开手机连接，远端会话继续运行。','Detach this phone and leave the remote session running.')
    : t('普通 SSH 任务可能结束，无法恢复。','Plain SSH tasks may stop and cannot be resumed.');
  confirmAction(detach,message,()=>{
    send('detach',s.id);
    s.state='offline';
    if (current===s) library();
    if (!s.keep || !s.started) removeSession(s);
    else { dispose(s);render(); }
  });
}
function sessionMenu(s) {
  const list = [];
  if (current!==s) list.push([connected(s)?t('打开','Open'):resume,()=>{openTab(s);if (!connected(s)) connect(s);}]);
  if (connected(s)) list.push([detach,()=>disconnect(s),'danger']);
  else list.push([forgetSession,()=>confirmAction(forgetSession,
    t('只移除手机上的记录。远端会话若还在运行，可用下方名称手动接回。','Only remove the phone record. If still running, the remote session can be attached by name.')+
    (s.keep && remoteName(s)?'\n'+remoteName(s):''),()=>removeSession(s)),'danger']);
  list.push([help,showHelp]);
  menu(nameFor(s),address(hostFor(s))+(s.keep && remoteName(s)?'\n'+remoteName(s):''),list);
}
function showHelp() {
  menu(help,t('点主机新建或选择远端终端，点会话接回。原生模式只需远端 robotou。服务器重启或退出 Shell 后会话可能结束。重连不会重发命令。','Tap a host to start or select a remote shell. Tap a session to return. Native mode uses robotou on the host. Reboots or shell exit may end it. Commands are never replayed.')+
    '\n\n'+t('双指缩放字号。点 Ctrl 后再点一个字母。','Pinch to resize text. Tap Ctrl, then a letter.')+
    '\n\n'+t('主机页','Hosts')+'   n / Ctrl+F / Alt+N / F2 / Delete\n'+t('保存','Save')+'   Ctrl+S\n'+t('操作','Actions')+'   Alt+A\n'+help+'   Alt+K\n'+
    t('复制 / 粘贴','Copy / paste')+'   Ctrl+Shift+C / V\n'+t('返回（终端中 Esc 发给远端）','Back (Esc goes to the shell)')+'   Android ↩\n\nrobotou Android 0.2.1  ·  JSch  ·  xterm.js',[]);
}
function back() {
  if (actions.open) actions.close();
  else if (sheet.open) sheet.close();
  else if (current) library();
  else if (query.value) {query.value='';render();}
  else send('background','');
}
function paste() {
  if (current?.state==='online') send('paste',current.id,{label:address(hostFor(current))});
}
function copy() {
  if (!current) return;
  const data = current.term.getSelection();
  if (!data) return toast(t('请先选择终端文本','Select terminal text first.'));
  send('copy',current.id,{data});
}
$('#back').onclick=library;
$('#help').onclick=showHelp;
$('#more').onclick=()=>sessionMenu(current);
$('#switch').onclick=()=>menu(switcher,'',[
  ...sessions.map(s=>[nameFor(s)+' · '+(s.state==='online'?strings.online:address(hostFor(s))),()=>openTab(s)]),
  ['＋  '+newSession,library]
]);
$('#retry').onclick=()=>connect(current);
const keys = [['Esc','\x1b'],['Ctrl'],['Tab','\t'],['←','D'],['↑','A'],['↓','B'],['→','C'],
  [t('粘贴','Paste'),paste],[t('复制','Copy'),copy],['^C','\x03'],['/','/'],['-','-'],['|','|'],['~','~']];
for (const [label,value] of keys) {
  const b = button(label,()=>{
    if (current?.state!=='online') return;
    if (typeof value==='function') return value();
    current.term.focus();
    if (label==='Ctrl') return resetCtrl(!ctrl);
    const arrow = ['A','B','C','D'].includes(value);
    const prefix = current.term.modes.applicationCursorKeysMode?'\x1bO':'\x1b[';
    send('data',current.id,{data:arrow?prefix+value:value});
    resetCtrl();
  });
  if (label==='Ctrl') b.id='ctrl';
  b.onpointerdown=e=>e.preventDefault();
  $('#keys').append(b);
}
function terminalBytes(value) {
  if (Uint8Array.fromBase64) return Uint8Array.fromBase64(value);
  // Older Android WebViews do not have the typed-array decoder.
  const bytes = atob(value);
  const data = new Uint8Array(bytes.length);
  for (let i=0;i<bytes.length;i++) data[i]=bytes.charCodeAt(i);
  return data;
}
function receive([event,id,value]) {
  if (event==='back') return back();
  if (strings[event]) return toast(strings[event]);
  const s = sessions.find(s=>s.id===id);
  if (!s) return;
  if (event==='selected') {
    s.remote=value;
    // A desktop session may already have a disconnected shortcut on this phone.
    sessions=sessions.filter(other=>{
      if (other===s || connected(other) || other.hostId!==s.hostId ||
          other.mode!=='robotou' || other.remote!==value) return true;
      dispose(other);return false;
    });
    s.started=true;
    persist();updateShell();render();
    return;
  }
  if (event==='state') {
    // Save the recovery ID before the exec channel acknowledges the PTY.
    if (value==='opening') { s.started=true; persist(); return; }
    s.state=value;
    // Remove the connection notice before measuring the PTY.
    if (current===s) updateShell();
    if (value==='online') {
      s.started=true;
      if (current===s) {fit(s);s.term.focus();}
    }
    if (value==='noTmux' && !s.resuming) s.started=false;
    if (s!==current && !connected(s)) dispose(s);
    persist();render();
  } else if (event==='output' && s.term) {
    const terminal=s.term;
    terminal.write(terminalBytes(value),()=>{if(s.term===terminal) send('ack',id);});
  } else if (event==='paste' && current===s && s.state==='online') s.term.paste(value);
}
window.addEventListener('message',e=>{
  if (port || e.data!=='ready' || !e.ports[0]) return;
  port=e.ports[0];
  port.onmessage=evt=>receive(JSON.parse(evt.data));
});
new ResizeObserver(()=>{if (current) fit(current);}).observe($('#panes'));
document.addEventListener('keydown',e=>{
  const key=e.key.toLowerCase();
  if (e.altKey && key==='k' && !sheet.open && !actions.open) {
    e.preventDefault();e.stopPropagation();showHelp();return;
  }
  if (actions.open || sheet.open) {
    if (e.ctrlKey && key==='s' && sheet.open) {e.preventDefault();form.requestSubmit();}
    if (key==='escape') {e.preventDefault();back();}
    return;
  }
  if (e.altKey && key==='a') {
    e.preventDefault();e.stopPropagation();
    if (current) sessionMenu(current); else menu(options,'',[[newHost,()=>edit(null)],[help,showHelp]]);
  } else if ((e.altKey && key==='n') || (!current && e.ctrlKey && key==='f')) {
    e.preventDefault();e.stopPropagation();library();query.focus();
  } else if (!current && e.target.closest('#hosts .row') && (key==='f2' || key==='delete')) {
    const host = hosts.find(h=>h.id===e.target.closest('.row').dataset.id);
    e.preventDefault();
    if (key==='f2') edit(host);
    else hostMenu(host);
  } else if (!current && key==='escape') back();
  else if (!current && !e.altKey && !e.ctrlKey && e.target!==query && key==='n') {e.preventDefault();edit(null);}
},true);
render();
