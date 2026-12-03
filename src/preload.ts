export function preLoadCheck(){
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
