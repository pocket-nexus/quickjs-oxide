/** @jsxImportSource perceus-ui */
/**
 * Perceus-UI v1 Embedded & Desktop Component Kit (`perceus-ui/kit`).
 *
 * Implements `Button`, `Toggle`, `Slider`, `Progress`, `ListItem`, `Card`, `Badge`,
 * `Dialog`, `Modal`, `Toast`, `ActionBar`, `VirtualList`, `FocusScope`, `FocusGrid`,
 * and `OnScreenKeyboard` strictly in the Perceus-UI dialect (zero module-level mutable state).
 */

import { count, cx, select } from "./kernel/codecs";
import {
  __pui_allocFocusScopeId,
  __pui_backspaceActiveInput,
  __pui_submitActiveInput,
  __pui_typeIntoActiveInput,
} from "./kernel/input";
import {
  For,
  Portal,
  Scroll,
  Show,
  Text,
  View,
  __pui_FocusRegion,
  local,
} from "./kernel/runtime";
import type {
  ArraySource,
  Focus,
  GestureEvent,
  HitRect,
  PuiElement,
  PuiNode,
  Slot,
  StyleProps,
} from "./types";

// ---------------------------------------------------------------------------
// FocusScope & FocusGrid (`programming-model.md` Section 14)
// ---------------------------------------------------------------------------

export interface FocusScopeProps {
  readonly trap?: boolean;
  readonly children?: Slot;
}

export function FocusScope(props: FocusScopeProps): PuiElement {
  const state = local({ scopeId: 0 });
  const scopeId = state.scopeId > 0 ? state.scopeId : __pui_allocFocusScopeId();
  return (
    <__pui_FocusRegion scopeId={scopeId} trap={props.trap !== false}>
      {props.children}
    </__pui_FocusRegion>
  );
}

export interface FocusGridProps {
  readonly columns: number;
  readonly trap?: boolean;
  readonly children?: Slot;
}

export function FocusGrid(props: FocusGridProps): PuiElement {
  const state = local({ scopeId: 0 });
  const scopeId =
    props.trap
      ? state.scopeId > 0
        ? state.scopeId
        : __pui_allocFocusScopeId()
      : 0;
  return (
    <__pui_FocusRegion
      scopeId={scopeId}
      trap={Boolean(props.trap)}
      gridCols={Math.max(1, props.columns)}
    >
      {props.children}
    </__pui_FocusRegion>
  );
}

// ---------------------------------------------------------------------------
// Button
// ---------------------------------------------------------------------------

export interface ButtonProps {
  readonly label?: string;
  readonly variant?: "primary" | "secondary" | "ghost" | "danger";
  readonly disabled?: boolean;
  readonly focusable?: boolean;
  readonly class?: string;
  readonly style?: StyleProps;
  readonly debugName?: string;
  readonly onPress?: () => void;
  readonly onLongPress?: () => void;
  readonly children?: Slot;
}

export function Button(props: ButtonProps): PuiElement {
  const variant = props.variant ?? "primary";
  const variantClass =
    variant === "danger"
      ? "bg-[#dc2626] active:bg-[#b91c1c]"
      : variant === "secondary"
        ? "bg-[#334155] active:bg-[#475569]"
        : variant === "ghost"
          ? "bg-transparent active:bg-[#1e293b]"
          : "bg-[#2563eb] active:bg-[#1d4ed8]";

  return (
    <View
      class={cx(
        "px-4 py-2 rounded-lg items-center justify-center flex-row gap-1",
        variantClass,
        props.disabled && "opacity-50",
        props.class,
      )}
      style={props.style}
      focusable={props.disabled ? false : (props.focusable ?? true)}
      debugName={props.debugName}
      onPress={props.disabled ? undefined : props.onPress}
      onLongPress={props.disabled ? undefined : props.onLongPress}
    >
      {props.label !== undefined ? (
        <Text class="text-sm font-bold text-white">{props.label}</Text>
      ) : null}
      {props.children}
    </View>
  );
}

// ---------------------------------------------------------------------------
// Toggle (Switch)
// ---------------------------------------------------------------------------

export interface ToggleProps {
  readonly checked: boolean;
  readonly label?: string;
  readonly disabled?: boolean;
  readonly focusable?: boolean;
  readonly class?: string;
  readonly debugName?: string;
  readonly onChange: (checked: boolean) => void;
}

export function Toggle(props: ToggleProps): PuiElement {
  return (
    <View
      class={cx(
        "flex-row items-center justify-between gap-3 py-1",
        props.disabled && "opacity-50",
        props.class,
      )}
      focusable={props.disabled ? false : (props.focusable ?? true)}
      debugName={props.debugName}
      onPress={props.disabled ? undefined : () => props.onChange(!props.checked)}
    >
      {props.label !== undefined ? (
        <Text class="text-sm text-white">{props.label}</Text>
      ) : null}
      <View
        class={cx(
          "w-12 h-7 rounded-xl px-1 items-center flex-row",
          props.checked ? "bg-[#22c55e]" : "bg-[#475569]",
        )}
      >
        <View
          class="w-5 h-5 rounded-lg bg-white"
          style={{ translateX: props.checked ? 18 : 0 }}
        />
      </View>
    </View>
  );
}

// ---------------------------------------------------------------------------
// Slider
// ---------------------------------------------------------------------------

export interface SliderProps {
  readonly value: number;
  readonly min?: number;
  readonly max?: number;
  readonly step?: number;
  readonly width?: number;
  readonly label?: string;
  readonly showValue?: boolean;
  readonly hitRect?: HitRect;
  readonly class?: string;
  readonly debugName?: string;
  readonly onChange: (value: number) => void;
}

function snapSliderValue(raw: number, minVal: number, maxVal: number, stepVal: number): number {
  const clamped = Math.max(minVal, Math.min(maxVal, raw));
  if (stepVal <= 0) return clamped;
  const steps = Math.round((clamped - minVal) / stepVal);
  return Math.max(minVal, Math.min(maxVal, minVal + steps * stepVal));
}

export function Slider(props: SliderProps): PuiElement {
  const minVal = props.min ?? 0;
  const maxVal = props.max ?? 100;
  const stepVal = props.step ?? 1;
  const trackWidth = props.width ?? 180;
  const span = Math.max(1e-6, maxVal - minVal);
  const ratio = Math.max(0, Math.min(1, (props.value - minVal) / span));
  const fillWidth = Math.round(ratio * trackWidth);

  const handlePan = (e: GestureEvent) => {
    const next = snapSliderValue(minVal + e.ratioX * span, minVal, maxVal, stepVal);
    props.onChange(next);
  };

  return (
    <View class={cx("flex-col gap-1", props.class)} debugName={props.debugName}>
      {props.label !== undefined || props.showValue ? (
        <View class="flex-row items-center justify-between">
          {props.label !== undefined ? (
            <Text class="text-sm text-[#cbd5e1]">{props.label}</Text>
          ) : null}
          {props.showValue ? (
            <Text class="text-sm font-bold text-white">{`${props.value}`}</Text>
          ) : null}
        </View>
      ) : null}
      <View class="flex-row items-center gap-2">
        <View
          class="w-7 h-7 rounded-lg bg-[#334155] items-center justify-center"
          focusable
          debugName={props.debugName ? `${props.debugName}-dec` : undefined}
          onPress={() =>
            props.onChange(snapSliderValue(props.value - stepVal, minVal, maxVal, stepVal))
          }
        >
          <Text class="text-sm font-bold text-white">-</Text>
        </View>
        <View
          class="h-4 rounded-lg bg-[#1e293b] justify-center"
          style={{ width: trackWidth }}
          hitRect={props.hitRect ?? { x: 0, y: 0, w: trackWidth, h: 24 }}
          debugName={props.debugName ? `${props.debugName}-track` : undefined}
          onPanStart={handlePan}
          onPanMove={handlePan}
        >
          <View class="h-4 rounded-lg bg-[#3b82f6]" style={{ width: fillWidth }} />
        </View>
        <View
          class="w-7 h-7 rounded-lg bg-[#334155] items-center justify-center"
          focusable
          debugName={props.debugName ? `${props.debugName}-inc` : undefined}
          onPress={() =>
            props.onChange(snapSliderValue(props.value + stepVal, minVal, maxVal, stepVal))
          }
        >
          <Text class="text-sm font-bold text-white">+</Text>
        </View>
      </View>
    </View>
  );
}

// ---------------------------------------------------------------------------
// Progress
// ---------------------------------------------------------------------------

export interface ProgressProps {
  readonly value: number;
  readonly max?: number;
  readonly width?: number;
  readonly label?: string;
  readonly class?: string;
  readonly barClass?: string;
  readonly debugName?: string;
}

export function Progress(props: ProgressProps): PuiElement {
  const maxVal = Math.max(1, props.max ?? 100);
  const trackW = props.width ?? 200;
  const ratio = Math.max(0, Math.min(1, props.value / maxVal));
  const fillW = Math.round(ratio * trackW);

  return (
    <View class={cx("flex-col gap-1", props.class)} debugName={props.debugName}>
      {props.label !== undefined ? (
        <Text class="text-xs text-[#94a3b8]">{props.label}</Text>
      ) : null}
      <View class="h-3 rounded-md bg-[#1e293b]" style={{ width: trackW }}>
        <View
          class={props.barClass ?? "h-3 rounded-md bg-[#22c55e]"}
          style={{ width: fillW }}
        />
      </View>
    </View>
  );
}

// ---------------------------------------------------------------------------
// Badge
// ---------------------------------------------------------------------------

export interface BadgeProps {
  readonly text: string | number;
  readonly tone?: "default" | "info" | "success" | "warn" | "danger";
  readonly class?: string;
  readonly debugName?: string;
}

export function Badge(props: BadgeProps): PuiElement {
  const tone = props.tone ?? "default";
  const bg =
    tone === "success"
      ? "bg-[#166534]"
      : tone === "warn"
        ? "bg-[#854d0e]"
        : tone === "danger"
          ? "bg-[#991b1b]"
          : tone === "info"
            ? "bg-[#1e40af]"
            : "bg-[#334155]";

  return (
    <View
      class={cx("px-2 py-0.5 rounded-md items-center justify-center", bg, props.class)}
      debugName={props.debugName}
    >
      <Text class="text-xs font-bold text-white">{`${props.text}`}</Text>
    </View>
  );
}

// ---------------------------------------------------------------------------
// Card
// ---------------------------------------------------------------------------

export interface CardProps {
  readonly title?: string;
  readonly subtitle?: string;
  readonly tone?: "default" | "info" | "warn" | "accent";
  readonly headerRight?: Slot;
  readonly class?: string;
  readonly style?: StyleProps;
  readonly debugName?: string;
  readonly onPress?: () => void;
  readonly children?: Slot;
}

export function Card(props: CardProps): PuiElement {
  const tone = props.tone ?? "default";
  const toneBg =
    tone === "warn"
      ? "bg-[#422006]"
      : tone === "info"
        ? "bg-[#172554]"
        : tone === "accent"
          ? "bg-[#1e1b4b]"
          : "bg-[#0f172a]";

  return (
    <View
      class={cx("p-3 rounded-xl flex-col gap-2", toneBg, props.class)}
      style={props.style}
      debugName={props.debugName}
      focusable={Boolean(props.onPress)}
      onPress={props.onPress}
    >
      {props.title !== undefined || props.headerRight !== undefined ? (
        <View class="flex-row items-center justify-between">
          <View class="flex-col">
            {props.title !== undefined ? (
              <Text class="text-base font-bold text-white">{props.title}</Text>
            ) : null}
            {props.subtitle !== undefined ? (
              <Text class="text-xs text-[#94a3b8]">{props.subtitle}</Text>
            ) : null}
          </View>
          {props.headerRight}
        </View>
      ) : null}
      {props.children}
    </View>
  );
}

// ---------------------------------------------------------------------------
// ListItem
// ---------------------------------------------------------------------------

export interface ListItemProps {
  readonly title: string;
  readonly subtitle?: string;
  readonly leading?: Slot;
  readonly trailing?: Slot;
  readonly selected?: boolean;
  readonly focusable?: boolean;
  readonly class?: string;
  readonly debugName?: string;
  readonly onPress?: () => void;
  readonly onLongPress?: () => void;
}

export function ListItem(props: ListItemProps): PuiElement {
  return (
    <View
      class={cx(
        "px-3 py-2 rounded-lg flex-row items-center justify-between gap-2",
        props.selected ? "bg-[#1d4ed8]" : "bg-[#1e293b]",
        props.class,
      )}
      focusable={props.focusable ?? Boolean(props.onPress)}
      debugName={props.debugName}
      onPress={props.onPress}
      onLongPress={props.onLongPress}
    >
      <View class="flex-row items-center gap-2">
        {props.leading}
        <View class="flex-col">
          <Text class="text-sm font-bold text-white">{props.title}</Text>
          {props.subtitle !== undefined ? (
            <Text class="text-xs text-[#94a3b8]">{props.subtitle}</Text>
          ) : null}
        </View>
      </View>
      {props.trailing}
    </View>
  );
}

// ---------------------------------------------------------------------------
// Dialog & Modal (`Portal` + `FocusScope`)
// ---------------------------------------------------------------------------

export interface DialogProps {
  readonly title?: string;
  readonly description?: string;
  readonly header?: Slot;
  readonly confirmLabel?: string;
  readonly cancelLabel?: string;
  readonly onConfirm?: () => void;
  readonly onCancel?: () => void;
  readonly class?: string;
  readonly debugName?: string;
  readonly children?: Slot;
}

export function Dialog(props: DialogProps): PuiElement {
  return (
    <View
      class={cx("p-4 rounded-[16px] bg-[#0f172a] flex-col gap-3", props.class)}
      debugName={props.debugName ?? "dialog"}
    >
      {props.header !== undefined ? (
        props.header
      ) : props.title !== undefined ? (
        <Text class="text-lg font-bold text-white">{props.title}</Text>
      ) : null}
      {props.description !== undefined ? (
        <Text class="text-sm text-[#cbd5e1]">{props.description}</Text>
      ) : null}
      {props.children}
      {props.onConfirm !== undefined || props.onCancel !== undefined ? (
        <View class="flex-row justify-end gap-2">
          {props.onCancel !== undefined ? (
            <Button
              label={props.cancelLabel ?? "Cancel"}
              variant="secondary"
              debugName="dialog-cancel"
              onPress={props.onCancel}
            />
          ) : null}
          {props.onConfirm !== undefined ? (
            <Button
              label={props.confirmLabel ?? "OK"}
              variant="primary"
              debugName="dialog-confirm"
              onPress={props.onConfirm}
            />
          ) : null}
        </View>
      ) : null}
    </View>
  );
}

export interface ModalProps {
  readonly open: boolean;
  readonly title?: string;
  readonly onClose?: () => void;
  readonly trapFocus?: boolean;
  readonly class?: string;
  readonly backdropClass?: string;
  readonly debugName?: string;
  readonly children?: Slot;
}

export function Modal(props: ModalProps): PuiElement {
  return (
    <Show when={props.open}>
      <Portal>
        <FocusScope trap={props.trapFocus !== false}>
          <View
            class={
              props.backdropClass ??
              "w-full h-full bg-[#000000cc] items-center justify-center p-4"
            }
            debugName={props.debugName ?? "modal-backdrop"}
          >
            <View
              class={cx("p-4 rounded-[16px] bg-[#0f172a] flex-col gap-3", props.class)}
              debugName={props.debugName ? `${props.debugName}-panel` : "modal-panel"}
            >
              {props.title !== undefined || props.onClose !== undefined ? (
                <View class="flex-row items-center justify-between gap-4">
                  {props.title !== undefined ? (
                    <Text class="text-lg font-bold text-white">{props.title}</Text>
                  ) : null}
                  {props.onClose !== undefined ? (
                    <Button
                      label="Close"
                      variant="ghost"
                      debugName="modal-close"
                      onPress={props.onClose}
                    />
                  ) : null}
                </View>
              ) : null}
              {props.children}
            </View>
          </View>
        </FocusScope>
      </Portal>
    </Show>
  );
}

// ---------------------------------------------------------------------------
// Toast (`Portal`)
// ---------------------------------------------------------------------------

export interface ToastProps {
  readonly open: boolean;
  readonly message: string;
  readonly tone?: "info" | "success" | "warn" | "danger";
  readonly actionLabel?: string;
  readonly onAction?: () => void;
  readonly onDismiss?: () => void;
  readonly debugName?: string;
}

export function Toast(props: ToastProps): PuiElement {
  const tone = props.tone ?? "info";
  const bg =
    tone === "success"
      ? "bg-[#166534]"
      : tone === "warn"
        ? "bg-[#854d0e]"
        : tone === "danger"
          ? "bg-[#991b1b]"
          : "bg-[#1e293b]";

  return (
    <Show when={props.open}>
      <Portal>
        <View
          class={cx(
            "px-4 py-2 rounded-xl flex-row items-center justify-between gap-3",
            bg,
          )}
          debugName={props.debugName ?? "toast"}
          onPress={props.onDismiss}
        >
          <Text class="text-sm text-white">{props.message}</Text>
          {props.actionLabel !== undefined && props.onAction !== undefined ? (
            <Button
              label={props.actionLabel}
              variant="secondary"
              onPress={props.onAction}
            />
          ) : null}
        </View>
      </Portal>
    </Show>
  );
}

// ---------------------------------------------------------------------------
// ActionBar
// ---------------------------------------------------------------------------

export interface ActionBarItem {
  readonly keyLabel?: string;
  readonly label: string;
  readonly primary?: boolean;
  readonly disabled?: boolean;
  readonly debugName?: string;
  readonly onPress: () => void;
}

export interface ActionBarProps {
  readonly actions: readonly ActionBarItem[];
  readonly class?: string;
  readonly debugName?: string;
}

export function ActionBar(props: ActionBarProps): PuiElement {
  return (
    <View
      class={cx(
        "px-3 py-2 bg-[#0f172a] flex-row items-center justify-around gap-2",
        props.class,
      )}
      debugName={props.debugName ?? "action-bar"}
    >
      <For each={props.actions} key={(_act, idx) => idx}>
        {(act) => (
          <Button
            label={act.keyLabel ? `[${act.keyLabel}] ${act.label}` : act.label}
            variant={act.primary ? "primary" : "secondary"}
            disabled={act.disabled}
            debugName={act.debugName}
            onPress={act.onPress}
          />
        )}
      </For>
    </View>
  );
}

// ---------------------------------------------------------------------------
// VirtualList (Windowed Row Mounting by `rowHeight`, `programming-model.md` Section 8)
// ---------------------------------------------------------------------------

export interface VirtualListProps<T> {
  readonly each: ArraySource<T>;
  readonly key: (item: Focus<T>, index: number) => number | string;
  readonly rowHeight?: number;
  readonly itemHeight?: number;
  readonly estimateHeight?: number;
  readonly viewportHeight: number;
  readonly overscan?: number;
  readonly initialOffset?: number;
  readonly scrollTop?: number;
  readonly onScroll?: (offset: number) => void;
  readonly onEndReached?: (offset: number) => void;
  readonly class?: string;
  readonly debugName?: string;
  readonly fallback?: PuiNode;
  readonly children: (item: Focus<T>, index: number) => PuiNode;
}

export function VirtualList<T>(props: VirtualListProps<T>): PuiElement {
  void select;
  const ui = local({ offset: props.initialOffset ?? 0 });
  const rowH = Math.max(1, props.rowHeight ?? props.itemHeight ?? props.estimateHeight ?? 24);
  const viewH = Math.max(rowH, props.viewportHeight);
  const overscan = Math.max(0, props.overscan ?? 2);
  const activeOffset = props.scrollTop ?? ui.offset;

  const totalRows = count(props.each, () => true);
  const totalHeight = totalRows * rowH;

  const startIdx = Math.max(0, Math.floor(activeOffset / rowH) - overscan);
  const endIdx = Math.min(totalRows, Math.ceil((activeOffset + viewH) / rowH) + overscan);

  return (
    <Scroll
      class={cx("w-full", props.class)}
      style={{ height: viewH }}
      contentHeight={totalHeight}
      viewportHeight={viewH}
      initialOffset={props.initialOffset}
      debugName={props.debugName ?? "virtual-list"}
      onScroll={(off) => {
        ui.offset = off;
        props.onScroll?.(off);
      }}
      onEndReached={props.onEndReached}
    >
      <Show when={totalRows > 0} fallback={props.fallback}>
        <View style={{ height: totalHeight, translateY: startIdx * rowH }}>
          <For
            each={props.each}
            key={(item, idx) => props.key(item, idx)}
            where={(_item, idx) => idx >= startIdx && idx < endIdx}
          >
            {(item, idx) => (
              <View style={{ height: rowH }}>
                {props.children(item, startIdx + idx)}
              </View>
            )}
          </For>
        </View>
      </Show>
    </Scroll>
  );
}

// ---------------------------------------------------------------------------
// OnScreenKeyboard (Embedded QWERTY + Symbol Touch Keyboard wired to `TextInput`)
// ---------------------------------------------------------------------------

const OSK_ROWS_LOWER: readonly (readonly string[])[] = [
  ["q", "w", "e", "r", "t", "y", "u", "i", "o", "p"],
  ["a", "s", "d", "f", "g", "h", "j", "k", "l"],
  ["z", "x", "c", "v", "b", "n", "m"],
];

const OSK_ROWS_UPPER: readonly (readonly string[])[] = [
  ["Q", "W", "E", "R", "T", "Y", "U", "I", "O", "P"],
  ["A", "S", "D", "F", "G", "H", "J", "K", "L"],
  ["Z", "X", "C", "V", "B", "N", "M"],
];

const OSK_ROWS_SYM: readonly (readonly string[])[] = [
  ["1", "2", "3", "4", "5", "6", "7", "8", "9", "0"],
  ["-", "/", ":", ";", "(", ")", "$", "&", "@"],
  [".", ",", "?", "!", "'", "+", "="],
];

export interface OnScreenKeyboardProps {
  readonly open?: boolean;
  readonly value?: string;
  readonly onInput?: (nextValue: string) => void;
  readonly onSubmit?: () => void;
  readonly onClose?: () => void;
  readonly class?: string;
  readonly debugName?: string;
}

export function OnScreenKeyboard(props: OnScreenKeyboardProps): PuiElement {
  const kb = local({ shifted: false, symbols: false });
  const isOpen = props.open !== false;
  const rows = kb.symbols
    ? OSK_ROWS_SYM
    : kb.shifted
      ? OSK_ROWS_UPPER
      : OSK_ROWS_LOWER;

  const emitChar = (ch: string) => {
    if (props.onInput !== undefined) {
      props.onInput((props.value ?? "") + ch);
    } else {
      __pui_typeIntoActiveInput(ch);
    }
  };

  const emitBackspace = () => {
    if (props.onInput !== undefined) {
      const cur = props.value ?? "";
      props.onInput(cur.length > 0 ? cur.slice(0, -1) : "");
    } else {
      __pui_backspaceActiveInput();
    }
  };

  const emitSubmit = () => {
    if (props.onSubmit !== undefined) {
      props.onSubmit();
    } else {
      __pui_submitActiveInput();
    }
  };

  return (
    <Show when={isOpen}>
      <View
        class={cx("p-2 rounded-[16px] bg-[#0f172a] flex-col gap-1.5", props.class)}
        debugName={props.debugName ?? "on-screen-keyboard"}
      >
        <For each={rows} key={(_row, idx) => idx}>
          {(row) => (
            <View class="flex-row items-center justify-center gap-1">
              <For each={row} key={(ch) => ch}>
                {(ch) => (
                  <View
                    class="w-9 h-9 rounded-lg bg-[#1e293b] active:bg-[#3b82f6] items-center justify-center"
                    focusable
                    debugName={`osk-key-${ch}`}
                    onPress={() => emitChar(ch)}
                  >
                    <Text class="text-sm font-bold text-white">{ch}</Text>
                  </View>
                )}
              </For>
            </View>
          )}
        </For>
        <View class="flex-row items-center justify-center gap-1.5">
          <Button
            label={kb.symbols ? "ABC" : "123"}
            variant="secondary"
            debugName="osk-mode"
            onPress={() => {
              kb.symbols = !kb.symbols;
            }}
          />
          {!kb.symbols ? (
            <Button
              label={kb.shifted ? "SHIFT*" : "Shift"}
              variant="secondary"
              debugName="osk-shift"
              onPress={() => {
                kb.shifted = !kb.shifted;
              }}
            />
          ) : null}
          <Button
            label="Space"
            variant="secondary"
            debugName="osk-space"
            onPress={() => emitChar(" ")}
          />
          <Button
            label="Bksp"
            variant="secondary"
            debugName="osk-backspace"
            onPress={emitBackspace}
          />
          <Button
            label="Enter"
            variant="primary"
            debugName="osk-enter"
            onPress={emitSubmit}
          />
          {props.onClose !== undefined ? (
            <Button
              label="Hide"
              variant="ghost"
              debugName="osk-hide"
              onPress={props.onClose}
            />
          ) : null}
        </View>
      </View>
    </Show>
  );
}
