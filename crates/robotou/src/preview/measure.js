(() => {
  const rows = [];
  const stride = STRIDE;
  const total = document.documentElement.scrollHeight;
  const pages = Math.max(1, Math.ceil(total / stride));
  const offset = (Math.min(PAGE_NUMBER, pages) - 1) * stride;
  const duplicates = new Map();
  const headings = new Map();
  for (const node of document.querySelectorAll('[id],a[name]')) {
    const id = node.id || node.getAttribute('name');
    if (id && id.length <= 384 && !headings.has(id)) headings.set(id, node);
    if (headings.size >= 256) break;
  }
  for (const node of document.querySelectorAll('h1,h2,h3,h4,h5,h6')) {
    const slug = node.textContent.trim().toLowerCase().replace(/[^\p{L}\p{N}_\s-]/gu,'').replace(/\s+/g,'-');
    const count = duplicates.get(slug) || 0;
    duplicates.set(slug, count + 1);
    const id = count ? slug + '-' + count : slug;
    if (!headings.has(id)) headings.set(id, node);
    if (headings.size >= 256) break;
  }
  const positions = [];
  for (const [name, node] of headings) {
    if (name.length <= 384) positions.push([name, Math.max(0, Math.floor(node.getBoundingClientRect().top))]);
    if (positions.length >= 256) break;
  }
  outer: for (const a of document.querySelectorAll('a[href]')) {
    const href = a.getAttribute('href');
    if (!href || href.length > 8192) continue;
    let dest = null;
    if (href.startsWith('#')) {
      let id = href.slice(1);
      try { id = decodeURIComponent(id); } catch {}
      dest = document.getElementById(id) || headings.get(id);
    }
    for (const r of a.getClientRects()) {
      if (r.y < offset || r.y >= offset + stride) continue;
      rows.push({href, x: Math.max(0,Math.floor(r.x)), y: Math.max(0,Math.floor(r.y - offset)),
          w: Math.ceil(r.width), h: Math.ceil(r.height),
          anchor: dest ? Math.max(0,Math.floor(dest.getBoundingClientRect().top)) : null});
      if (rows.length >= 256) break outer;
    }
  }
  if (pages > 1 || document.documentElement.scrollWidth > innerWidth) {
    const clip = document.createElement("div");
    clip.style.cssText = "margin:0!important;padding:0!important;border:0!important;display:block!important;overflow:hidden!important;position:relative!important;height:" +
        Math.min(total-offset, stride) + "px!important";
    const body = document.body;
    document.documentElement.appendChild(clip);
    clip.appendChild(body);
    clip.scrollTop = offset;
  }
  return JSON.stringify([rows, positions, pages > 1 ? pages : 0]);
})()
