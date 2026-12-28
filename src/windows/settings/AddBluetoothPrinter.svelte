<script lang="ts">
  import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw';
  import { untrack } from 'svelte';
  import { addBluetoothPrinter, listBluetoothDevices, type BluetoothDevice } from '$lib/agent';
  import { Button } from '$lib/components/ui/button';
  import { Input } from '$lib/components/ui/input';
  import { Label } from '$lib/components/ui/label';
  import * as Select from '$lib/components/ui/select';
  import { describeError } from '$lib/errors';
  import { t } from '$lib/i18n/index.svelte';

  const MAX_NAME = 64;

  /**
   * `refreshKey` changes when the panel regains focus, so a printer just paired in the system's
   * settings shows up.
   */
  let {
    refreshKey,
    onadded,
    oncancel,
  }: { refreshKey: number; onadded: () => void; oncancel: () => void } = $props();

  let devices = $state<BluetoothDevice[]>();
  let address = $state('');
  let name = $state('');
  let error = $state('');
  let searching = $state(false);
  let saving = $state(false);
  const selected = $derived(devices?.find((device) => device.address === address));

  /**
   * Chooses a device, and names the printer after it unless the user wrote a name. A device without
   * a name leaves it to the user: sites see the name, and must not learn the address.
   */
  function choose(device: BluetoothDevice): void {
    if (!name.trim() || name === nameOf(selected)) name = nameOf(device);
    address = device.address;
  }

  function nameOf(device: BluetoothDevice | undefined): string {
    return Array.from(device?.name ?? '')
      .slice(0, MAX_NAME)
      .join('');
  }

  /** `_refreshKey` is only read so the effect below runs again when it changes. */
  async function search(_refreshKey?: number): Promise<void> {
    if (searching) return;
    searching = true;
    error = '';
    try {
      const found = await listBluetoothDevices();
      // A search can miss a device: the chosen one stays.
      const chosen = selected;
      if (chosen && !found.some((device) => device.address === chosen.address)) found.push(chosen);
      devices = found;
      const printer = found.find((device) => device.printer);
      if (!chosen && printer) choose(printer);
    } catch (e) {
      devices = undefined;
      error = describeError(e);
    } finally {
      searching = false;
    }
  }

  $effect(() => {
    const key = refreshKey;
    untrack(() => void search(key));
  });

  async function add(): Promise<void> {
    if (!selected) return;
    saving = true;
    error = '';
    try {
      await addBluetoothPrinter(name, selected);
      onadded();
    } catch (e) {
      error = describeError(e);
    } finally {
      saving = false;
    }
  }
</script>

<form
  class="flex flex-col gap-3 rounded-md border p-3"
  onsubmit={(event) => {
    event.preventDefault();
    void add();
  }}
>
  <p class="text-xs text-muted-foreground">{t('settings.printers.addBluetoothDescription')}</p>
  {#if devices?.length === 0 && !searching}
    <p role="status" class="text-sm">{t('settings.printers.noDevices')}</p>
  {:else if devices?.length}
    <div class="flex flex-col gap-2">
      <Label for="bluetooth-device">{t('settings.printers.device')}</Label>
      <Select.Root
        type="single"
        value={address}
        onValueChange={(value: string) => {
          const device = devices?.find((known) => known.address === value);
          if (device) choose(device);
        }}
      >
        <Select.Trigger id="bluetooth-device" class="w-full">
          <span class="truncate">
            {selected ? selected.name || selected.address : t('settings.printers.chooseDevice')}
          </span>
        </Select.Trigger>
        <Select.Content>
          {#each devices as device (device.address)}
            <Select.Item value={device.address} label={device.name || device.address}>
              {#if device.name}<span class="truncate">{device.name}</span>{/if}
              <span class="text-xs text-muted-foreground">{device.address}</span>
            </Select.Item>
          {/each}
        </Select.Content>
      </Select.Root>
    </div>
    <div class="flex flex-col gap-2">
      <Label for="bluetooth-name">{t('settings.printers.name')}</Label>
      <Input
        id="bluetooth-name"
        maxlength={MAX_NAME}
        placeholder={t('settings.printers.namePlaceholder')}
        bind:value={name}
      />
    </div>
  {/if}
  {#if searching}
    <p role="status" class="text-xs text-muted-foreground">{t('settings.printers.searching')}</p>
  {/if}
  {#if error}
    <p role="alert" class="text-xs text-destructive">{error}</p>
  {/if}
  <div class="flex justify-end gap-2">
    <Button
      variant="ghost"
      size="sm"
      class="mr-auto"
      disabled={searching}
      onclick={() => void search()}
    >
      <RefreshCwIcon class={['size-4', searching && 'animate-spin']} />
      {t('settings.printers.searchAgain')}
    </Button>
    <Button variant="ghost" size="sm" onclick={oncancel}>{t('settings.printers.cancel')}</Button>
    <Button type="submit" size="sm" disabled={saving || !selected || !name.trim()}>
      {t('settings.printers.confirmAdd')}
    </Button>
  </div>
</form>
