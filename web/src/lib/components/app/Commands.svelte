<script lang="ts">
	import Icon from '#lib/components/Icon.svelte';
	import { get, post, errorMessage, type AppDetail, type CommandRun } from '#lib/api.ts';
	import { ago, dateTime, duration } from '#lib/format.ts';
	import Status from '#lib/components/Status.svelte';

	let { app }: { app: AppDetail } = $props();

	let runs = $state<CommandRun[]>([]);
	let loaded = $state(false);
	let loadError = $state('');
	let openOutput = $state<string | null>(null);

	const running = $derived(runs.some((r) => r.status === 'running'));

	async function refresh() {
		try {
			runs = await get<CommandRun[]>(`/commands?app_id=${encodeURIComponent(app.id)}`);
			loadError = '';
		} catch (e) {
			loadError = errorMessage(e);
		} finally {
			loaded = true;
		}
	}
	$effect(() => {
		refresh();
	});
	// Follow commands in progress until they finish.
	$effect(() => {
		if (!running) return;
		const timer = setInterval(refresh, 2000);
		return () => clearInterval(timer);
	});

	let command = $state('');
	let formError = $state('');
	let starting = $state(false);

	async function start(e: SubmitEvent) {
		e.preventDefault();
		formError = '';
		starting = true;
		try {
			const run = await post<CommandRun>('/commands', { app_id: app.id, command });
			command = '';
			openOutput = run.id;
			await refresh();
		} catch (err) {
			formError = errorMessage(err);
		} finally {
			starting = false;
		}
	}
</script>

<section class="panel w-full max-w-none">
	<div class="panel-head">
		<h2>Run a command</h2>
	</div>

	<form class="grid gap-3 border-b border-line p-5 sm:grid-cols-[1fr_auto] sm:items-start" onsubmit={start}>
		<label>
			<span class="label">Command</span>
			<input class="input mono" bind:value={command} placeholder="npm run migrate" required spellcheck="false" autocomplete="off" disabled={!app.active_deployment_id} />
		</label>
		<button class="btn btn-primary sm:mt-[22px]" disabled={starting || !app.active_deployment_id}>
			{#if starting}<Icon name="progress_activity" size={18} class="animate-spin motion-reduce:animate-none" />{:else}<Icon name="play_arrow" size={18} />{/if} Run
		</button>
		{#if !app.active_deployment_id}<p class="text-[13px] text-muted sm:col-span-2">Deploy the app first.</p>{/if}
		{#if formError}<p class="text-[13px] text-bad sm:col-span-2" role="alert">{formError}</p>{/if}
	</form>

	{#if loadError}
		<p class="m-5 rounded-md bg-bad-soft px-3 py-2 text-[13px] text-bad" role="alert">Could not load commands: {loadError}</p>
	{/if}

	<ul class="divide-y divide-line text-[13px]">
		{#each runs as r (r.id)}
			<li>
				<button
					class="flex w-full items-center gap-3 px-5 py-2.5 text-left hover:bg-hover"
					aria-expanded={openOutput === r.id}
					onclick={() => (openOutput = openOutput === r.id ? null : r.id)}
				>
					<Status status={r.status === 'running' ? 'running_job' : r.status} size="sm" />
					<code class="mono min-w-0 flex-1 truncate text-text" title={r.command}>{r.command}</code>
					<span class="text-xs text-muted" title={dateTime(r.started_at)}>{ago(r.started_at)}</span>
					<span class="w-14 text-right text-xs tabular-nums text-muted">{r.finished_at ? duration(r.started_at, r.finished_at) : ''}</span>
					<Icon name="chevron_right" size={16} class="text-muted transition-transform {openOutput === r.id ? 'rotate-90' : ''}" />
				</button>
				{#if openOutput === r.id}
					{#if r.error}<p class="px-5 pb-2 text-xs text-bad">{r.error}</p>{/if}
					<pre class="mono mx-5 mb-3 max-h-72 overflow-auto rounded-md border border-line bg-raised p-3 text-xs whitespace-pre-wrap">{r.status === 'running' ? 'Running… output appears when the command finishes.' : (r.output ?? 'No output.')}</pre>
				{/if}
			</li>
		{:else}
			<li class="px-5 py-8 text-center text-muted">{loaded ? 'No commands run yet.' : 'Loading…'}</li>
		{/each}
	</ul>
</section>
