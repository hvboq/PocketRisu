export function preLoadCheck(){
    if (typeof window !== 'undefined' && typeof window.history?.replaceState === 'function') {
        try {
            const current = new URL(window.location.href)
            if (current.searchParams.has('force_app')) {
                current.searchParams.delete('force_app')
                const nextUrl = `${current.pathname}${current.search}${current.hash}`
                window.history.replaceState(window.history.state, '', nextUrl)
            }
        } catch {}
    }

    //Add beforeunload event listener to prevent the user from leaving the page
    window.addEventListener('beforeunload', (e) => {
        if ((globalThis as typeof globalThis & { __POCKETRISU_DESKTOP_NAVIGATING__?: boolean }).__POCKETRISU_DESKTOP_NAVIGATING__) {
            return
        }
        e.preventDefault()
        //legacy browser
        e.returnValue = true
    })

    return true;
}
