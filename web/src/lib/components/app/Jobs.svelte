<script lang="ts">
	import Icon from '#lib/components/Icon.svelte';
	import { get, post, patch, del, errorMessage, type AppDetail, type Job, type JobRun } from '#lib/api.ts';
	import { ago, dateTime, describeCron, duration, until } from '#lib/format.ts';
	import { notify } from '#lib/toast.svelte.ts';
	import Status from '#lib/components/Status.svelte';
	import Confirm from '#lib/components/Confirm.svelte';

	let { app }: { app: AppDetail } = $props();

	let jobs = $state<Job[]>([]);
	let loaded = $state(false);
	let loadError = $state('');
	let openRuns = $state<string | null>(null);
	let runs = $state<Record<string, JobRun[]>>({});
	let openOutput = $state<string | null>(null);

	const running = $derived(jobs.some((j) => j.last_run?.status === 'running'));

	async function refresh() {
		try {
			jobs = await get<Job[]>(`/jobs?app_id=${encodeURIComponent(app.id)}`);
			if (openRuns) runs[openRuns] = await get<JobRun[]>(`/jobs/${openRuns}/runs`);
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
	// Follow runs in progress until they finish.
	$effect(() => {
		if (!running) return;
		const timer = setInterval(refresh, 2000);
		return () => clearInterval(timer);
	});

	/** Why a schedule is not firing, or when it fires next. */
	function schedule(job: Job): string {
		if (!job.enabled) return 'Paused';
		if (!app.active_deployment_id) return 'Waiting for the first deploy';
		if (app.status === 'stopped') return 'Paused while the app is stopped';
		return `Next run ${until(job.next_run_at)}`;
	}

	let command = $state('');
	let cron = $state('0 3 * * *');
	let formError = $state('');
	let creating = $state(false);
	const cronHint = $derived(describeCron(cron));

	async function create(e: SubmitEvent) {
		e.preventDefault();
		formError = '';
		creating = true;
		try {
			await post('/jobs', { app_id: app.id, command, cron_expr: cron });
			command = '';
			notify('Job scheduled.');
			await refresh();
		} catch (err) {
			formError = errorMessage(err);
		} finally {
			creating = false;
		}
	}

	async function run(job: Job) {
		try {
			await post(`/jobs/${job.id}/run`);
			notify('Job started.');
			await refresh();
		} catch (e) {
			notify(errorMessage(e), 'bad');
		}
	}

	async function toggle(job: Job) {
		try {
			await patch(`/jobs/${job.id}`, { enabled: !job.enabled });
			await refresh();
		} catch (e) {
			notify(errorMessage(e), 'bad');
		}
	}

	async function showRuns(job: Job) {
		openRuns = openRuns === job.id ? null : job.id;
		openOutput = null;
		if (openRuns) {
			try {
				runs[job.id] = await get<JobRun[]>(`/jobs/${job.id}/runs`);
			} catch (e) {
				notify(errorMessage(e), 'bad');
			}
		}
	}

	let deleting = $state<Job | null>(null);
	let deleteOpen = $state(false);
	let deleteBusy = $state(false);
	async function remove() {
		if (!deleting) return;
		deleteBusy = true;
		try {
			await del(`/jobs/${deleting.id}`);
			deleteOpen = false;
			notify('Job deleted.');
			await refresh();
		} catch (e) {
			notify(errorMessage(e), 'bad');
		} finally {
			deleteBusy = false;
		}
	}
</script>

<section class="panel w-full max-w-none">
	<div class="panel-head">
		<h2>Scheduled jobs</h2>
	</div>

	{#if loadError}
		<p class="m-5 rounded-md bg-bad-soft px-3 py-2 text-[13px] text-bad" role="alert">Could not load jobs: {loadError}</p>
	{/if}

	<ul class="divide-y divide-line border-b border-line">
		{#each jobs as job (job.id)}
			<li class="px-5 py-3 text-[13px] {job.last_run?.status === 'failed' ? 'bg-bad-soft' : ''}">
				<div class="flex flex-wrap items-start gap-3">
					<div class="min-w-0 flex-1">
						<code class="mono block truncate text-text" title={job.command}>{job.command}</code>
						<div class="mt-0.5 text-xs text-muted" title={job.cron_expr}>
							{describeCron(job.cron_expr) ?? job.cron_expr} · {schedule(job)}
						</div>
						<div class="mt-0.5 flex items-center gap-2 text-xs text-muted">
							{#if job.last_run}
								<Status status={job.last_run.status === 'running' ? 'running_job' : job.last_run.status} size="sm" />
								<span title={dateTime(job.last_run.started_at)}>{ago(job.last_run.started_at)}</span>
							{:else}Never run{/if}
						</div>
						{#if job.last_run?.error}<div class="mt-0.5 truncate text-xs text-bad" title={job.last_run.error}>{job.last_run.error}</div>{/if}
					</div>
					<div class="flex flex-wrap gap-1">
						<button class="btn btn-sm" disabled={job.last_run?.status === 'running'} onclick={() => run(job)}><Icon name="play_arrow" size={16} /> Run now</button>
						<button class="btn btn-ghost btn-sm" aria-pressed={openRuns === job.id} onclick={() => showRuns(job)}><Icon name="history" size={17} /> History</button>
						<button class="btn btn-ghost btn-sm" onclick={() => toggle(job)}>
							{#if job.enabled}<Icon name="pause" size={17} /> Pause{:else}<Icon name="play_arrow" size={17} /> Resume{/if}
						</button>
						<button
							class="btn btn-ghost btn-sm btn-icon text-bad"
							aria-label="Delete job"
							onclick={() => {
								deleting = job;
								deleteOpen = true;
							}}><Icon name="delete" size={17} /></button
						>
					</div>
				</div>
				{#if openRuns === job.id}
					<ul class="mt-3 divide-y divide-line rounded-md border border-line bg-raised text-xs">
						{#each runs[job.id] ?? [] as r (r.id)}
							<li>
								<button
									class="flex w-full items-center gap-3 px-3 py-2 text-left hover:bg-hover"
									aria-expanded={openOutput === r.id}
									onclick={() => (openOutput = openOutput === r.id ? null : r.id)}
								>
									<Status status={r.status === 'running' ? 'running_job' : r.status} size="sm" />
									<span class="text-muted" title={dateTime(r.started_at)}>{ago(r.started_at)}</span>
									<span class="text-muted">{r.trigger}</span>
									<span class="tabular-nums text-muted">{r.finished_at ? duration(r.started_at, r.finished_at) : ''}</span>
									<Icon name="chevron_right" size={16} class="ml-auto text-muted transition-transform {openOutput === r.id ? 'rotate-90' : ''}" />
								</button>
								{#if openOutput === r.id}
									{#if r.error}<p class="px-3 pb-2 text-bad">{r.error}</p>{/if}
									<pre class="mono mx-3 mb-3 max-h-72 overflow-auto rounded-md border border-line bg-surface p-3 whitespace-pre-wrap">{r.output ?? 'No output.'}</pre>
								{/if}
							</li>
						{:else}<li class="px-3 py-2 text-muted">No runs yet.</li>{/each}
					</ul>
				{/if}
			</li>
		{:else}
			<li class="px-5 py-8 text-center text-muted">{loaded ? 'No scheduled jobs.' : 'Loading…'}</li>
		{/each}
	</ul>

	<form class="grid gap-3 p-5 sm:grid-cols-[1fr_220px_auto] sm:items-start" onsubmit={create}>
		<label>
			<span class="label">Command</span>
			<input class="input mono" bind:value={command} placeholder="npm run cleanup" required spellcheck="false" autocomplete="off" />
		</label>
		<label>
			<span class="label">Schedule (cron, UTC)</span>
			<input class="input mono" bind:value={cron} placeholder="0 3 * * *" required spellcheck="false" autocomplete="off" />
			{#if cronHint}<span class="mt-1 block text-xs text-muted">{cronHint}</span>{/if}
		</label>
		<button class="btn btn-primary sm:mt-[22px]" disabled={creating}>
			{#if creating}<Icon name="progress_activity" size={18} class="animate-spin motion-reduce:animate-none" />{:else}<Icon name="add" size={18} />{/if} Add job
		</button>
		{#if formError}<p class="text-[13px] text-bad sm:col-span-3" role="alert">{formError}</p>{/if}
	</form>
</section>

<Confirm bind:open={deleteOpen} title="Delete job?" confirmLabel="Delete job" danger busy={deleteBusy} onconfirm={remove}>
	<code class="text-text">{deleting?.command}</code> stops running on its schedule, and its run history is deleted.
</Confirm>
