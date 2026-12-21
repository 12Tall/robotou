(() => {
    const x = POINT_X, y = POINT_Y
    window.scrollTo({left: x - innerWidth / 2, top: y - innerHeight / 2, behavior: 'instant'})
    const el = document.elementFromPoint(x - scrollX, y - scrollY)
    if (!el) return
    const link = el.closest('a[href]')
    if (link) {
        const url = new URL(link.href, location.href)
        if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password || link.hasAttribute('download')) return
        link.target = '_self'
    }
    const target = el.closest('a,button,input,textarea,label') || el
    target.focus?.({preventScroll: true})
    target.click?.()
})()
