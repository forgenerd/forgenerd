<script lang="ts">
	import Icon from '#lib/components/Icon.svelte';
	import { notify } from '#lib/toast.svelte.ts';
	import { parseDotenv } from '#lib/dotenv.ts';
	import { newEnvRow, type EnvRow } from '#lib/envRows.ts';

	let {
		rows = $bindable(),
		builds,
		title = 'Environment variables'
	}: { rows: EnvRow[]; builds: boolean; title?: string } = $props();

	// Pasting a .env file fills in the rows; nothing is saved until the form is saved.
	let pasting = $state(false);
	let pasted = $state('');
	let pasteSecret = $state(true);
	let pasteErrors = $state<string[]>([]);
	function closePaste() {
		pasting = false;
		pasted = '';
		pasteErrors = [];
	}
	function applyPaste() {
		const { vars, errors } = parseDotenv(pasted);
		pasteErrors = errors;
		if (errors.length) return;
		if (vars.size === 0) {
			pasteErrors = ['No variables found.'];
			return;
		}
		let added = 0;
		let updated = 0;
		rows = rows.filter((row) => row.key.trim() || row.value);
		for (const [key, value] of vars) {
			const row = rows.find((r) => r.key.trim() === key);
			if (row) {
				row.value = value;
				row.secret = pasteSecret;
				updated++;
			} else {
				rows.push(newEnvRow(key, value, pasteSecret));
				added++;
			}
		}
		closePaste();
		const parts = [added && `${added} added`, updated && `${updated} updated`].filter(Boolean).join(', ');
		notify(`${parts}. Save changes to apply.`);
	}
</script>

<section class="panel">
	<div class="panel-head">
		<h2>{title}</h2>
		<div class="flex gap-2">
			<button type="button" class="btn btn-sm" onclick={() => (pasting ? closePaste() : (pasting = true))} aria-expanded={pasting}>
				<Icon name="description" size={17} /> Paste .env
			</button>
			<button type="button" class="btn btn-sm" onclick={() => rows.push(newEnvRow())}><Icon name="add" size={17} /> Add</button>
		</div>
	</div>
	{#if pasting}
		<div class="grid gap-3 border-b border-line px-5 py-4">
			<label>
				<span class="label">Contents of a .env file</span>
				<textarea
					class="input mono" rows="6"
					bind:value={pasted}
					placeholder={'DATABASE_URL=postgres://user:pass@main-db:5432/app\nNODE_ENV=production'}
					spellcheck="false"
					autocomplete="off"
				></textarea>
				<span class="mt-1 block text-xs text-muted">Existing variables with the same name are replaced. Comments and <code>export</code> are ignored.</span>
			</label>
			{#if pasteErrors.length}
				<ul role="alert" class="rounded-md bg-bad-soft px-3 py-2 text-[13px] text-bad">
					{#each pasteErrors as message (message)}<li>{message}</li>{/each}
				</ul>
			{/if}
			<div class="flex flex-wrap items-center gap-3">
				<button type="button" class="btn btn-sm btn-primary" onclick={applyPaste} disabled={!pasted.trim()}>Add variables</button>
				<button type="button" class="btn btn-sm btn-ghost" onclick={closePaste}>Cancel</button>
				<label class="flex items-center gap-1.5 text-xs text-muted">
					<input type="checkbox" bind:checked={pasteSecret} />
					<Icon name="lock" size={14} /> Mark as secret
				</label>
			</div>
		</div>
	{/if}
	<div class="divide-y divide-line">
		{#each rows as row, i (i)}
			<div class="grid items-center gap-2 px-5 py-2.5 {builds ? 'sm:grid-cols-[minmax(0,14rem)_minmax(0,1fr)_auto_auto_auto]' : 'sm:grid-cols-[minmax(0,14rem)_minmax(0,1fr)_auto_auto]'}">
				<input class="input mono" bind:value={row.key} placeholder="NAME" readonly={row.stored} aria-label="Variable name" spellcheck="false" />
				<input
					class="input mono"
					type={row.secret ? 'password' : 'text'}
					bind:value={row.value}
					placeholder={row.stored && row.storedSecret ? 'stored · type to replace' : 'value'}
					aria-label="Value of {row.key || 'new variable'}"
					autocomplete="off"
					spellcheck="false"
				/>
				{#if builds}
					<label class="flex items-center gap-1.5 text-xs text-muted" title="Also pass to the build">
						<input type="checkbox" bind:checked={row.build} />
						<Icon name="build" size={14} /> Build
					</label>
				{/if}
				<label class="flex items-center gap-1.5 text-xs text-muted" title="Secret values are write-only">
					<input type="checkbox" bind:checked={row.secret} disabled={row.stored && row.storedSecret && row.value === ''} />
					<Icon name="lock" size={14} /> Secret
				</label>
				<button type="button" class="btn btn-ghost btn-sm btn-icon" aria-label="Remove {row.key}" onclick={() => rows.splice(i, 1)}><Icon name="close" size={18} /></button>
			</div>
		{:else}
			<p class="px-5 py-6 text-center text-[13px] text-muted">No environment variables.</p>
		{/each}
	</div>
</section>
