<script lang="ts">
    import { language } from "src/lang";
    import ShButton from "src/lib/UI/GUI/ShButton.svelte";
    import { DBState } from 'src/ts/stores.svelte';
    import { alertMd, notifySuccess } from "src/ts/alert";
    import { downloadFile } from "src/ts/globalApi.svelte";
    import { getDatabase } from "src/ts/storage/database.svelte";
    import { isNodeServer } from "src/ts/platform";

</script>

<!-- Action rows (label + help left, button right) matching the row layout. -->
<div class="flex items-center justify-between gap-3 py-3 border-t border-darkborderc">
    <div class="flex flex-col min-w-0">
        <span class="text-sm text-textcolor">{language.showStatistics}</span>
        <p class="text-xs text-textcolor2 mt-0.5">{language.showStatisticsDesc}</p>
    </div>
<ShButton
    variant="outline"
    size="sm"
    className="shrink-0"
    onclick={async () => {
        let mdTable = "| Type | Value |\n| --- | --- |\n"
        const s = DBState.db.statics
        for (const key in s) {
            mdTable += `| ${key} | ${s[key]} |\n`
        }
        mdTable += `\n\n<small>${language.staticsDisclaimer}</small>`
        alertMd(mdTable)
    }}
>
{language.settingActionView}
</ShButton>
</div>

<div class="flex items-center justify-between gap-3 py-3 border-t border-darkborderc">
    <div class="flex flex-col min-w-0">
        <span class="text-sm text-textcolor">{language.exportSettingsReport}</span>
        <p class="text-xs text-textcolor2 mt-0.5">{language.exportSettingsReportDesc}</p>
    </div>
<ShButton
    variant="outline"
    size="sm"
    className="shrink-0"
    onclick={async () => {
        const db = safeStructuredClone(getDatabase({
            snapshot: true
        }))

        const keyToRemove = [
            'characters', 'loreBook', 'plugins', 'account', 'personas', 'username', 'userIcon', 'userNote',
            'modules', 'enabledModules', 'botPresets', 'characterOrder', 'webUiUrl',
            'hordeConfig', 'novelai', 'koboldURL', 'ooba', 'ainconfig', 'personaPrompt', 'promptTemplate',
            'deeplOptions', 'deeplXOptions', 'google', 'customPromptTemplateToggle', 'globalChatVariables', 'comfyConfig',
            'comfyUiUrl', 'translatorPrompt', 'translatorPresets', 'translatorPresetId', 'customModels', 'mcpURLs', 'authRefreshes',
            'vertexAccessToken', 'vertexClientEmail', 'novellistAPI', 'wavespeedImage', 'falToken'
        ]
        for(const key in db) {
            const lowerKey = key.toLowerCase()
            if(
                keyToRemove.includes(key) ||
                lowerKey.includes('key') || lowerKey.includes('proxy') ||
                lowerKey.includes('hypa') || lowerKey.includes('accesstoken') ||
                lowerKey.includes('refreshtoken') || lowerKey.includes('authtoken') ||
                lowerKey.includes('apitoken') || lowerKey.includes('secret') ||
                lowerKey.includes('password') || lowerKey.includes('credential') ||
                lowerKey.includes('oauth')
            ) {
                delete db[key]
            }
        }

        //@ts-expect-error meta is not defined in Database type, added for settings export report
        db.meta = {
            isNodeServer: isNodeServer,
            protocol: location.protocol
        }

        const json = JSON.stringify(db, null, 2)
        await downloadFile('risuai-settings-report.json', new TextEncoder().encode(json))
        await navigator.clipboard.writeText(json)
        notifySuccess(language.settingsExported)
        

    }}
>
{language.settingActionExport}
</ShButton>
</div>
