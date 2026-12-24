// In WebKitGTK this runs in the measurement world. The page receives ordinary
// DOM events. This code has no capability to read files or invoke host commands.
events => {
  const doc = document;
  const state = globalThis.__robotouPreviewState ||= { dirty: true };
  if (!state.observer) {
    state.edits = new WeakSet();
    const edited = e => { state.edits.add(e.target); state.dirty = true; };
    doc.addEventListener('input', edited, true);
    doc.addEventListener('change', edited, true);
    const changed = () => { state.dirty = true; };
    state.observer = new MutationObserver(changed);
    state.observer.observe(doc, {subtree:true, childList:true, attributes:true, characterData:true});
    doc.addEventListener('scroll', changed, true);
    doc.addEventListener('load', changed, true);
    doc.addEventListener('transitionend', changed, true);
    doc.addEventListener('animationend', changed, true);
  }
  // Skip the pixel transfer on unchanged static pages. A canvas can be
  // redrawn without a DOM mutation, so sample it while the pane is visible.
  if (!events.length && !state.dirty && !doc.querySelector('canvas') &&
      !doc.getAnimations().some(a => a.playState === 'running')) return '';
  state.dirty = false;
  const fire = (node, C, type, props={}) => node.dispatchEvent(new C(type, {
    bubbles:true, cancelable:true, composed:true, view:window, ...props
  }));
  const signal = (n, type) => fire(n, Event, type, {cancelable:false});
  const change = n => { signal(n, 'input'); signal(n, 'change'); };
  const focusable = 'button,a[href],input,textarea,select,summary,[contenteditable],[tabindex]';
  function scroll(node, dx, dy) {
    for (;node;node=node.parentElement) {
      const css = getComputedStyle(node);
      const x = node.scrollLeft, y = node.scrollTop;
      if (/auto|scroll/.test(css.overflowX)) node.scrollLeft += dx;
      if (/auto|scroll/.test(css.overflowY)) node.scrollTop += dy;
      if (x !== node.scrollLeft || y !== node.scrollTop) return;
    }
    window.scrollBy(dx,dy);
  }
  function slide(node,x,y) {
    const r=node.getBoundingClientRect(), old=node.value;
    const lo=node.min==='' ? 0 : +node.min, hi=node.max==='' ? 100 : +node.max;
    const f=r.width>=r.height ? (x-r.left)/r.width : (r.bottom-y)/r.height;
    node.value=lo+(hi-lo)*Math.max(0,Math.min(1,f));
    if (node.value!==old) signal(node,'input');
  }
  function pointer(e) {
    const {x,y,t}=e;
    const hit=doc.elementFromPoint(x,y) || doc.documentElement;
    const props={clientX:x,clientY:y,button:0,buttons:t==='up'?0:1,detail:1};
    if (t==='wheel') {
      if (fire(hit,WheelEvent,'wheel',{...props,buttons:0,deltaX:e.dx,deltaY:e.dy})) scroll(hit,e.dx,e.dy);
      return;
    }
    if (t==='down') {
      state.down=hit;
      state.double=e.double;
      state.start=hit.value;
    }
    const node=state.down;
    if (!node) return;
    const ok=fire(node,PointerEvent,'pointer'+t,{...props,pointerId:1,pointerType:'mouse',isPrimary:true});
    if (ok && fire(node,MouseEvent,'mouse'+t,props) && t==='down') {
      const field=hit.closest(focusable);
      if (field) field.focus({preventScroll:true});
      else doc.activeElement?.blur();
    }
    const slider=node.matches('input[type=range]:enabled');
    if (slider) slide(node,x,y);
    if (t!=='up') return;
    state.down=null;
    if (slider && node.value!==state.start) signal(node,'change');
    if (!node.isConnected || !node.contains(hit) || node.closest(':disabled')) return;
    if (node.matches('select')) {
      const options=[...node.options].filter(o=>!o.disabled);
      const next=options[(options.indexOf(node.selectedOptions[0])+1)%options.length];
      if (next) { next.selected=true; change(node); }
    }
    if (fire(node,MouseEvent,'click',props)) {
      const anchor=node.closest('a[href^="#"]');
      if (anchor) doc.getElementById(decodeURIComponent(anchor.hash.slice(1)))?.scrollIntoView();
    }
    if (state.double) fire(node,MouseEvent,'dblclick',{...props,detail:2});
  }
  function keyboard(e) {
    const n=doc.activeElement || doc.body, k=e.key;
    const key={key:k,shiftKey:!!e.shift};
    if (e.t==='paste') {
      if (n.matches('input,textarea') || n.isContentEditable) doc.execCommand('insertText',false,e.text);
      return;
    }
    if (!fire(n,KeyboardEvent,'keydown',key)) { fire(n,KeyboardEvent,'keyup',key); return; }
    const dir={ArrowLeft:-1,ArrowRight:1,ArrowUp:-1,ArrowDown:1}[k];
    if (k==='Tab') {
      const all=[...doc.querySelectorAll(focusable)].filter(v=>v.tabIndex>=0&&!v.disabled&&v.getClientRects().length);
      const i=all.indexOf(n);
      all[e.shift?(i<1?all.length-1:i-1):(i+1)%all.length]?.focus();
    } else if (k==='Escape') {
      doc.querySelector('dialog[open]')?.close();
      n.blur();
    } else if (dir && n.matches('select')) {
      const i=n.selectedIndex+dir;
      if(n.options[i]&&!n.options[i].disabled){n.selectedIndex=i; change(n);}
    } else if (dir && n.matches('input[type=range]')) {
      (k==='ArrowRight'||k==='ArrowUp')?n.stepUp():n.stepDown();
      change(n);
    } else if ((k==='Enter'||k===' ') && n.matches('button,summary,input[type=checkbox],input[type=radio],input[type=submit],input[type=button]')) {
      n.click();
    } else if (n.matches('input,textarea') || n.isContentEditable) {
      if (k==='Backspace') doc.execCommand('delete');
      else if (k==='Delete') doc.execCommand('forwardDelete');
      else if (k==='Enter') {
        if(n.matches('input')) n.form?.requestSubmit();
        else doc.execCommand('insertLineBreak');
      } else if(dir) getSelection().modify(e.shift?'extend':'move',dir<0?'backward':'forward',/Up|Down/.test(k)?'line':'character');
      else if([...k].length===1) doc.execCommand('insertText',false,k);
    } else if (k==='Enter' && n.matches('a')) n.click();
    else if (k==='Home'||k==='End') window.scrollTo(0,k==='Home'?0:doc.documentElement.scrollHeight);
    else {
      const h=innerHeight*.9,dy={ArrowUp:-40,ArrowDown:40,PageUp:-h,PageDown:h,' ':h}[k];
      if(dy) scroll(n,0,dy);
    }
    fire(n,KeyboardEvent,'keyup',key);
  }
  // Retain only edited ordinary controls from this document. Never replay
  // events, scripts or submissions. Match both position and field identity.
  function field(n, index) {
    if (!n || !['text','search','textarea','checkbox','radio','range','select-one'].includes(n.type)
        || n.disabled || n.readOnly || n.closest('[hidden], [inert]')
        || n.form?.autocomplete === 'off' || (n.autocomplete && n.autocomplete !== 'on')
        || /password|passwd|secret|token|pin|otp|credit|card|cvv/i.test(n.id+' '+n.name)
        || n.id.length + n.name.length > 128) return null;
    return JSON.stringify([index,n.type,n.id,n.name]);
  }
  const checked = n => n.type==='checkbox' || n.type==='radio';
  // Only uniquely named containers can survive a rebuild. A sibling index
  // would silently apply the offset to another panel after a layout change.
  function panels() {
    const byId = new Map(), nodes = doc.querySelectorAll('[id]');
    if (nodes.length>4096) return byId;
    for (const n of nodes) {
      if (!n.id || n.id.length>128) continue;
      byId.set(n.id,byId.has(n.id)?null:n);
    }
    return byId;
  }
  function panelKey(n) {
    if (!n || n===doc.scrollingElement || !(n instanceof HTMLElement) ||
        n.matches('input,textarea,select') || n.isContentEditable ||
        n.closest('[hidden],[inert]')) return null;
    const css=getComputedStyle(n);
    if (!/^(auto|scroll)$/.test(css.overflowX) && !/^(auto|scroll)$/.test(css.overflowY)) return null;
    return [n.tagName,n.parentElement?.id||'',n.getAttribute('role')||''];
  }
  function capture() {
    const rows = [], nodes = doc.querySelectorAll('input,textarea,select');
    let remaining = 7500;
    for (let i=0; i<Math.min(nodes.length,512) && rows.length<64; ++i) {
      const n=nodes[i];
      if (!state.edits.has(n)) continue;
      const key=field(n,i);
      if (!key) continue;
      const value=checked(n)?n.checked:n.value;
      if (value.length>2048) continue;
      const row = [i,key,value], size = new TextEncoder().encode(JSON.stringify(row)).length;
      if (size>remaining) continue;
      remaining-=size;
      rows.push(row);
    }
    const offsets=[];
    for (const [id,n] of panels()) {
      if (!n || (!n.scrollTop && !n.scrollLeft)) continue;
      const key=panelKey(n);
      if (!key) continue;
      const entry=[id,key,n.scrollLeft,n.scrollTop];
      const size=new TextEncoder().encode(JSON.stringify(entry)).length;
      if (size>remaining) continue;
      offsets.push(entry);
      remaining-=size;
      if (offsets.length===32) break;
    }
    return JSON.stringify([scrollX,scrollY,rows,offsets]);
  }
  function restore(saved) {
    const [x,y,rows,offsets=[]]=JSON.parse(saved), nodes=doc.querySelectorAll('input,textarea,select');
    for (const [i,key,value] of rows) {
      const n=nodes[i];
      if (!key || field(n,i)!==key) continue;
      if (checked(n)) n.checked=value;
      else n.value=value;
      state.edits.add(n);
    }
    const current=panels();
    for (const [id,key,left,top] of offsets) {
      const n=current.get(id), actual=panelKey(n);
      if (actual && JSON.stringify(actual)===JSON.stringify(key) &&
          Number.isFinite(left) && Number.isFinite(top)) n.scrollTo({left,top,behavior:'instant'});
    }
    window.scrollTo({left:x,top:y,behavior:'instant'});
  }
  if (events.length) state.interacted=true;
  for (const e of events) {
    try {
      if (e.t==='restore') restore(e.saved);
      else if (e.t==='blur') { doc.activeElement?.blur(); state.down=null; }
      else if (e.t==='jump') window.scrollTo(0,e.y);
      else if (e.t==='key'||e.t==='paste') keyboard(e);
      else pointer(e);
    } catch { /* A detached control must not stop future input. */ }
  }
  const anchors=[], links=[];
  for (const n of doc.querySelectorAll('[id],a[name]')) {
    const id=n.id||n.name;
    if(id && id.length<=384) anchors.push([id,Math.max(0,Math.floor(scrollY+n.getBoundingClientRect().top))]);
    if(anchors.length===256) break;
  }
  outer: for (const a of doc.querySelectorAll('a[href]')) {
    const href=a.getAttribute('href');
    if(!href||href.length>8192) continue;
    for (const r of a.getClientRects()) {
      if (r.bottom<=0||r.right<=0||r.top>=innerHeight||r.left>=innerWidth) continue;
      const x=Math.max(0,Math.floor(r.x)),y=Math.max(0,Math.floor(r.y));
      const anchor=href.startsWith('#')?anchors.find(([id])=>id===href.slice(1))?.[1]:null;
      links.push({href,x,y,w:Math.ceil(r.right-x),h:Math.ceil(r.bottom-y),anchor});
      if(links.length===256) break outer;
    }
  }
  return JSON.stringify([links,anchors,0,state.interacted?capture():null]);
}
