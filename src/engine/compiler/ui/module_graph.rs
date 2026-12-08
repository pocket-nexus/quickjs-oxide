//! Multi-module graph resolution, `PUI7xx` / `PUI201` checks, deterministic symbol
//! mangling, cross-module unified type environment, and reachability tree-shaking
//! (`docs/perceus-ui/implementation.md#23-the-module-graph`).
#![allow(dead_code, clippy::result_large_err, clippy::needless_range_loop)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::ui::ast::{
    ConstEnumValue, UiArrowBody, UiBindingPattern, UiCallArg, UiConstEnumDecl, UiExpr,
    UiInterfaceDecl, UiJsxAttr, UiJsxAttrValue, UiJsxChild, UiJsxNode, UiModuleAst, UiObjProp,
    UiParam, UiStmt, UiTopDecl, UiType, UiTypeAliasDecl, VarDeclKind, parse_ui_module,
};
use crate::engine::compiler::ui::diag::{UiDiagnostic, UiFixEdit, UiSpan};

pub type ModuleId = usize;

/// Built-in compiler intrinsics exported by `"perceus-ui"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IntrinsicKind {
    // App & State
    DefineApp,
    Tx,
    Local,
    Port,
    Command,
    Request,
    Stream,
    Buffer,
    Clone,
    Encode,
    Decode,
    Cx,
    NextRandom,
    DefineTheme,
    // Array combinators
    Count,
    Sum,
    Min,
    Max,
    Select,
    // Built-in host elements
    ElemView,
    ElemText,
    ElemImage,
    ElemTextInput,
    ElemScroll,
    ElemSprite,
    ElemSurface,
    // Built-in control-flow regions
    RegionShow,
    RegionSwitch,
    RegionMatch,
    RegionFor,
    RegionIndex,
    RegionVirtualList,
    RegionPortal,
    RegionDefer,
    RegionErrorBoundary,
}

impl IntrinsicKind {
    #[must_use]
    pub fn from_perceus_ui_export(name: &str) -> Option<Self> {
        Some(match name {
            "defineApp" => Self::DefineApp,
            "tx" => Self::Tx,
            "local" => Self::Local,
            "port" => Self::Port,
            "command" => Self::Command,
            "request" => Self::Request,
            "stream" => Self::Stream,
            "buffer" => Self::Buffer,
            "clone" => Self::Clone,
            "encode" => Self::Encode,
            "decode" => Self::Decode,
            "cx" => Self::Cx,
            "nextRandom" => Self::NextRandom,
            "defineTheme" => Self::DefineTheme,
            "count" => Self::Count,
            "sum" => Self::Sum,
            "min" => Self::Min,
            "max" => Self::Max,
            "select" => Self::Select,
            "View" => Self::ElemView,
            "Text" => Self::ElemText,
            "Image" => Self::ElemImage,
            "TextInput" => Self::ElemTextInput,
            "Scroll" => Self::ElemScroll,
            "Sprite" => Self::ElemSprite,
            "Surface" => Self::ElemSurface,
            "Show" => Self::RegionShow,
            "Switch" => Self::RegionSwitch,
            "Match" => Self::RegionMatch,
            "For" => Self::RegionFor,
            "Index" => Self::RegionIndex,
            "VirtualList" => Self::RegionVirtualList,
            "Portal" => Self::RegionPortal,
            "Defer" => Self::RegionDefer,
            "ErrorBoundary" => Self::RegionErrorBoundary,
            _ => return None,
        })
    }

    /// Host node type integer (`protocol.md` Section 1: 0 view, 1 text, 2 image, 3 surface).
    #[must_use]
    pub const fn host_node_type(self) -> Option<i32> {
        Some(match self {
            Self::ElemView | Self::ElemTextInput | Self::ElemScroll => 0,
            Self::ElemText => 1,
            Self::ElemImage | Self::ElemSprite => 2,
            Self::ElemSurface => 3,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BufferElemKind {
    Float32,
    Float64,
    Int32,
    Uint32,
    Int16,
    Uint16,
    Int8,
    Uint8,
    Uint8Clamped,
}

impl BufferElemKind {
    #[must_use]
    pub fn from_ctor_name(name: &str) -> Option<Self> {
        Some(match name {
            "Float32Array" => Self::Float32,
            "Float64Array" => Self::Float64,
            "Int32Array" => Self::Int32,
            "Uint32Array" => Self::Uint32,
            "Int16Array" => Self::Int16,
            "Uint16Array" => Self::Uint16,
            "Int8Array" => Self::Int8,
            "Uint8Array" => Self::Uint8,
            "Uint8ClampedArray" => Self::Uint8Clamped,
            _ => return None,
        })
    }

    #[must_use]
    pub const fn ctor_name(self) -> &'static str {
        match self {
            Self::Float32 => "Float32Array",
            Self::Float64 => "Float64Array",
            Self::Int32 => "Int32Array",
            Self::Uint32 => "Uint32Array",
            Self::Int16 => "Int16Array",
            Self::Uint16 => "Uint16Array",
            Self::Int8 => "Int8Array",
            Self::Uint8 => "Uint8Array",
            Self::Uint8Clamped => "Uint8ClampedArray",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortMemberKind {
    Command,
    Request,
    Stream,
}

#[derive(Clone, Debug)]
pub struct PortMemberDecl {
    pub op_index: u16,
    pub name: String,
    pub kind: PortMemberKind,
    pub param_types: Vec<UiType>,
    pub result_type: Option<UiType>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct LinkedPort {
    pub port_id: u16,
    pub module_id: ModuleId,
    pub local_name: String,
    pub mangled_name: String,
    pub capability: String,
    pub members: Vec<PortMemberDecl>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct LinkedBuffer {
    pub buffer_id: u16,
    pub module_id: ModuleId,
    pub local_name: String,
    pub mangled_name: String,
    pub elem_kind: BufferElemKind,
    pub length: usize,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct LinkedTx {
    pub tx_id: u16,
    pub stable_key: String,
    pub module_id: ModuleId,
    pub local_name: String,
    pub mangled_name: String,
    pub draft_param: UiParam,
    pub arg_params: Vec<UiParam>,
    pub fx_param: Option<String>,
    pub is_async: bool,
    pub body: Vec<UiStmt>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct LinkedComponent {
    pub comp_id: usize,
    pub module_id: ModuleId,
    pub local_name: String,
    pub mangled_name: String,
    pub type_params: Vec<String>,
    pub params: Vec<UiParam>,
    pub body: Vec<UiStmt>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct LinkedHelperFn {
    pub helper_id: usize,
    pub module_id: ModuleId,
    pub local_name: String,
    pub mangled_name: String,
    pub type_params: Vec<String>,
    pub params: Vec<UiParam>,
    pub ret_ty: Option<UiType>,
    pub is_async: bool,
    pub is_generator: bool,
    pub body: Vec<UiStmt>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct LinkedConst {
    pub const_id: usize,
    pub module_id: ModuleId,
    pub local_name: String,
    pub mangled_name: String,
    pub ty: Option<UiType>,
    pub init: UiExpr,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct LinkedAppEntry {
    pub module_id: ModuleId,
    pub init_sym: ResolvedSymbol,
    pub view_sym: ResolvedSymbol,
    pub subscriptions_sym: Option<ResolvedSymbol>,
    pub on_error_sym: Option<ResolvedSymbol>,
    pub explicit_schema: Option<u64>,
    pub migrate_sym: Option<ResolvedSymbol>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ResolvedSymbol {
    Intrinsic(IntrinsicKind),
    Tx(usize),
    Port(usize),
    Buffer(usize),
    Component(usize),
    Helper(usize),
    Const(usize),
    ConstEnum(ModuleId, String),
    Namespace(ModuleId),
    HostBinding(ModuleId, String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ResolvedTypeRef {
    Builtin(String),
    Interface(usize),
    TypeAlias(usize),
    ConstEnum(usize),
}

#[derive(Clone, Debug)]
pub struct LinkedInterface {
    pub id: usize,
    pub module_id: ModuleId,
    pub local_name: String,
    pub mangled_name: String,
    pub decl: UiInterfaceDecl,
}

#[derive(Clone, Debug)]
pub struct LinkedTypeAlias {
    pub id: usize,
    pub module_id: ModuleId,
    pub local_name: String,
    pub mangled_name: String,
    pub decl: UiTypeAliasDecl,
}

#[derive(Clone, Debug)]
pub struct LinkedConstEnum {
    pub id: usize,
    pub module_id: ModuleId,
    pub local_name: String,
    pub mangled_name: String,
    pub decl: UiConstEnumDecl,
}

#[derive(Clone, Debug)]
pub struct LinkedModule {
    pub id: ModuleId,
    pub logical_path: String,
    pub ast: UiModuleAst,
    pub value_scope: BTreeMap<String, ResolvedSymbol>,
    pub type_scope: BTreeMap<String, ResolvedTypeRef>,
    pub value_exports: BTreeMap<String, ResolvedSymbol>,
    pub type_exports: BTreeMap<String, ResolvedTypeRef>,
}

/// Complete linked multi-module compilation unit.
#[derive(Clone, Debug)]
pub struct LinkedProgram {
    pub entry_module: ModuleId,
    pub modules: Vec<LinkedModule>,
    pub interfaces: Vec<LinkedInterface>,
    pub type_aliases: Vec<LinkedTypeAlias>,
    pub const_enums: Vec<LinkedConstEnum>,
    pub ports: Vec<LinkedPort>,
    pub buffers: Vec<LinkedBuffer>,
    pub txs: Vec<LinkedTx>,
    pub components: Vec<LinkedComponent>,
    pub helpers: Vec<LinkedHelperFn>,
    pub consts: Vec<LinkedConst>,
    pub app: Option<LinkedAppEntry>,
    pub reachable_txs: BTreeSet<usize>,
    pub reachable_ports: BTreeSet<usize>,
    pub reachable_buffers: BTreeSet<usize>,
    pub reachable_components: BTreeSet<usize>,
    pub reachable_helpers: BTreeSet<usize>,
    pub reachable_consts: BTreeSet<usize>,
    pub diagnostics: Vec<UiDiagnostic>,
}

impl LinkedProgram {
    #[must_use]
    pub fn span_of(&self, module_id: ModuleId, span: Span) -> UiSpan {
        let m = &self.modules[module_id];
        UiSpan::from_bytes(
            &m.logical_path,
            &m.ast.source,
            span.start.byte_offset,
            span.end.byte_offset,
        )
    }

    #[must_use]
    pub fn resolve_value(&self, module_id: ModuleId, name: &str) -> Option<ResolvedSymbol> {
        self.modules[module_id].value_scope.get(name).cloned()
    }

    #[must_use]
    pub fn resolve_member_symbol(
        &self,
        module_id: ModuleId,
        expr: &UiExpr,
    ) -> Option<ResolvedSymbol> {
        match expr.peel_parens() {
            UiExpr::Ident(name, _) => self.resolve_value(module_id, name),
            UiExpr::Member {
                object,
                prop,
                optional: false,
                ..
            } => {
                if let UiExpr::Ident(ns_name, _) = object.peel_parens()
                    && let Some(ResolvedSymbol::Namespace(target_mod)) =
                        self.resolve_value(module_id, ns_name)
                {
                    return self.modules[target_mod].value_exports.get(prop).cloned();
                }
                None
            }
            _ => None,
        }
    }

    #[must_use]
    pub fn resolve_type(&self, module_id: ModuleId, name: &str) -> Option<ResolvedTypeRef> {
        if let Some((ns, member)) = name.split_once('.')
            && let Some(ResolvedSymbol::Namespace(target_mod)) = self.resolve_value(module_id, ns)
        {
            return self.modules[target_mod].type_exports.get(member).cloned();
        }
        self.modules[module_id].type_scope.get(name).cloned()
    }

    #[must_use]
    pub fn lookup_const_enum_member(
        &self,
        module_id: ModuleId,
        enum_name: &str,
        member: &str,
    ) -> Option<&ConstEnumValue> {
        let sym = self.resolve_value(module_id, enum_name)?;
        if let ResolvedSymbol::ConstEnum(m_id, local) = sym {
            let ce = self
                .const_enums
                .iter()
                .find(|c| c.module_id == m_id && c.local_name == local)?;
            return ce
                .decl
                .members
                .iter()
                .find(|(k, _)| k == member)
                .map(|(_, v)| v);
        }
        None
    }
}

/// Embedded standalone dialect source for `"perceus-ui/nav"`.
const EMBEDDED_PERCEUS_UI_NAV: &str = r#"
import { View, Text, Show, cx, type Focus, type Draft, type Slot } from "perceus-ui";

export interface NavEntry<R> {
  key: number;
  route: R;
}

export interface Nav<R> {
  stack: R[];
  index: number;
}

export function initNav<R>(initial: R): Nav<R> {
  return { stack: [initial], index: 0 };
}

export function createNav<R>(initial: R): Nav<R> {
  return { stack: [initial], index: 0 };
}

export function push<R>(nav: Draft<Nav<R>>, route: R): void {
  nav.stack.push(route);
  nav.index = nav.stack.length - 1;
}

export function pop<R>(nav: Draft<Nav<R>>): void {
  if (nav.stack.length > 1) {
    nav.stack.pop();
    nav.index = nav.stack.length - 1;
  }
}

export function replace<R>(nav: Draft<Nav<R>>, route: R): void {
  nav.stack[nav.index] = route;
}

export function resetTo<R>(nav: Draft<Nav<R>>, route: R): void {
  nav.stack.clear();
  nav.stack.push(route);
  nav.index = 0;
}

export function top<R>(nav: Focus<Nav<R>>): Focus<R> {
  return nav.stack[nav.index];
}

export function canPop<R>(nav: Focus<Nav<R>>): boolean {
  return nav.index > 0;
}

export function depth<R>(nav: Focus<Nav<R>>): number {
  return nav.stack.length;
}

export function Stack<R>(props: { nav: Focus<Nav<R>>; keepAlive?: number; class?: string; debugName?: string; children: Slot<[route: Focus<R>]> }) {
  return <View class={props.class ?? "flex-1 flex-col"} debugName={props.debugName}>{props.children(props.nav.stack[props.nav.index])}</View>;
}

export interface TabDefinition<Id = string> {
  readonly id: Id;
  readonly label: string;
  readonly badge?: string | number;
}

export function Tabs<Id = string>(props: {
  tabs?: readonly TabDefinition<Id>[];
  active: Id;
  onSelect?: (id: Id) => void;
  keepAlive?: boolean;
  class?: string;
  barClass?: string;
  tabClass?: string;
  activeTabClass?: string;
  contentClass?: string;
  debugName?: string;
  children: Slot<[tab: Id]>;
}) {
  return (
    <View class={props.class ?? "w-full flex-col gap-2"} debugName={props.debugName ?? "nav-tabs"}>
      <View class={props.barClass ?? "flex-row gap-2"} debugName="tabs-bar">
        {props.tabs.map((t) => (
          <View
            class={cx(
              props.tabClass ?? "px-3 py-2 rounded-lg items-center justify-center",
              t.id === props.active ? (props.activeTabClass ?? "bg-[#2563eb]") : "bg-[#1e293b]",
            )}
            focusable
            debugName={`tab-${t.id}`}
            onPress={() => props.onSelect(t.id)}
          >
            <Text class={t.id === props.active ? "text-sm font-bold text-white" : "text-sm text-[#94a3b8]"}>
              {t.label}
            </Text>
          </View>
        ))}
      </View>
      <View class={props.contentClass ?? "flex-col"} debugName="tabs-content">
        {props.tabs.map((t) => (
          <Show when={t.id === props.active} keepAlive>
            {props.children(t.id)}
          </Show>
        ))}
      </View>
    </View>
  );
}
"#;

/// Embedded standalone dialect source for `"perceus-ui/kit"`.
const EMBEDDED_PERCEUS_UI_KIT: &str = r#"
import { View, Text, Scroll, Portal, Show, VirtualList, cx, type Focus, type GestureEvent, type Slot } from "perceus-ui";

export { VirtualList };

export function Screen(props: { class?: string; children: Slot }) {
  return <View class={props.class ?? "flex-1 flex-col"}>{props.children}</View>;
}

export function Focusable(props: { class?: string; onPress?: () => void; children: Slot }) {
  return <View class={props.class ?? ""} focusable onPress={props.onPress}>{props.children}</View>;
}

export function FocusScope(props: { trap?: boolean; class?: string; children?: Slot }) {
  return <View class={props.class ?? ""}>{props.children}</View>;
}

export function FocusGrid(props: { columns?: number; cols?: number; trap?: boolean; class?: string; children?: Slot }) {
  return <View class={props.class ?? "flex-row flex-wrap"}>{props.children}</View>;
}

export interface ButtonProps {
  readonly label?: string;
  readonly variant?: "primary" | "secondary" | "ghost" | "danger";
  readonly disabled?: boolean;
  readonly focusable?: boolean;
  readonly class?: string;
  readonly debugName?: string;
  readonly onPress?: () => void;
  readonly onLongPress?: () => void;
  readonly children?: Slot;
}

export function Button(props: ButtonProps) {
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
      focusable
      debugName={props.debugName}
      onPress={props.onPress}
      onLongPress={props.onLongPress}
    >
      {props.label !== undefined && (
        <Text class="text-sm font-bold text-white">{props.label}</Text>
      )}
      {props.children}
    </View>
  );
}

export interface ToggleProps {
  readonly checked: boolean;
  readonly label?: string;
  readonly disabled?: boolean;
  readonly focusable?: boolean;
  readonly class?: string;
  readonly debugName?: string;
  readonly onChange: (checked: boolean) => void;
}

export function Toggle(props: ToggleProps) {
  return (
    <View
      class={cx(
        "flex-row items-center justify-between gap-3 py-1",
        props.disabled && "opacity-50",
        props.class,
      )}
      focusable
      debugName={props.debugName}
      onPress={() => props.onChange(!props.checked)}
    >
      {props.label !== undefined && (
        <Text class="text-sm text-white">{props.label}</Text>
      )}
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

function snapSliderValue(raw: number, minVal: number, maxVal: number, stepVal: number): number {
  const clamped = Math.max(minVal, Math.min(maxVal, raw));
  if (stepVal <= 0) return clamped;
  const steps = Math.round((clamped - minVal) / stepVal);
  return Math.max(minVal, Math.min(maxVal, minVal + steps * stepVal));
}

export interface SliderProps {
  readonly value: number;
  readonly min?: number;
  readonly max?: number;
  readonly step?: number;
  readonly width?: number;
  readonly label?: string;
  readonly showValue?: boolean;
  readonly class?: string;
  readonly debugName?: string;
  readonly onChange: (value: number) => void;
}

export function Slider(props: SliderProps) {
  const minVal = props.min ?? 0;
  const maxVal = props.max ?? 100;
  const stepVal = props.step ?? 1;
  const trackWidth = props.width ?? 180;
  const span = Math.max(1, maxVal - minVal);
  const ratio = Math.max(0, Math.min(1, (props.value - minVal) / span));
  const fillWidth = Math.round(ratio * trackWidth);
  return (
    <View class={cx("flex-col gap-1", props.class)} debugName={props.debugName}>
      {(props.label !== undefined || props.showValue) && (
        <View class="flex-row items-center justify-between">
          {props.label !== undefined && (
            <Text class="text-sm text-[#cbd5e1]">{props.label}</Text>
          )}
          {props.showValue && (
            <Text class="text-sm font-bold text-white">{`${props.value}`}</Text>
          )}
        </View>
      )}
      <View class="flex-row items-center gap-2">
        <View
          class="w-7 h-7 rounded-lg bg-[#334155] items-center justify-center"
          focusable
          onPress={() => props.onChange(snapSliderValue(props.value - stepVal, minVal, maxVal, stepVal))}
        >
          <Text class="text-sm font-bold text-white">-</Text>
        </View>
        <View class="h-4 rounded-lg bg-[#1e293b] justify-center" style={{ width: trackWidth }}>
          <View class="h-4 rounded-lg bg-[#3b82f6]" style={{ width: fillWidth }} />
        </View>
        <View
          class="w-7 h-7 rounded-lg bg-[#334155] items-center justify-center"
          focusable
          onPress={() => props.onChange(snapSliderValue(props.value + stepVal, minVal, maxVal, stepVal))}
        >
          <Text class="text-sm font-bold text-white">+</Text>
        </View>
      </View>
    </View>
  );
}

export interface ProgressProps {
  readonly value: number;
  readonly max?: number;
  readonly width?: number;
  readonly label?: string;
  readonly class?: string;
  readonly barClass?: string;
  readonly debugName?: string;
}

export function Progress(props: ProgressProps) {
  const maxVal = Math.max(1, props.max ?? 100);
  const trackW = props.width ?? 200;
  const ratio = Math.max(0, Math.min(1, props.value / maxVal));
  const fillW = Math.round(ratio * trackW);
  return (
    <View class={cx("flex-col gap-1", props.class)} debugName={props.debugName}>
      {props.label !== undefined && (
        <Text class="text-xs text-[#94a3b8]">{props.label}</Text>
      )}
      <View class="h-3 rounded-md bg-[#1e293b]" style={{ width: trackW }}>
        <View class={props.barClass ?? "h-3 rounded-md bg-[#22c55e]"} style={{ width: fillW }} />
      </View>
    </View>
  );
}

export interface BadgeProps {
  readonly text: string | number;
  readonly tone?: "default" | "info" | "success" | "warn" | "danger";
  readonly class?: string;
  readonly debugName?: string;
}

export function Badge(props: BadgeProps) {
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
    <View class={cx("px-2 py-0.5 rounded-md items-center justify-center", bg, props.class)} debugName={props.debugName}>
      <Text class="text-xs font-bold text-white">{`${props.text}`}</Text>
    </View>
  );
}

export interface CardProps {
  readonly title?: string;
  readonly subtitle?: string;
  readonly tone?: "default" | "info" | "warn" | "accent";
  readonly headerRight?: Slot;
  readonly class?: string;
  readonly debugName?: string;
  readonly onPress?: () => void;
  readonly children?: Slot;
}

export function Card(props: CardProps) {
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
      debugName={props.debugName}
      onPress={props.onPress}
    >
      {(props.title !== undefined || props.headerRight !== undefined) && (
        <View class="flex-row items-center justify-between">
          <View class="flex-col">
            {props.title !== undefined && (
              <Text class="text-base font-bold text-white">{props.title}</Text>
            )}
            {props.subtitle !== undefined && (
              <Text class="text-xs text-[#94a3b8]">{props.subtitle}</Text>
            )}
          </View>
          {props.headerRight}
        </View>
      )}
      {props.children}
    </View>
  );
}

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

export function ListItem(props: ListItemProps) {
  return (
    <View
      class={cx(
        "px-3 py-2 rounded-lg flex-row items-center justify-between gap-2",
        props.selected ? "bg-[#1d4ed8]" : "bg-[#1e293b]",
        props.class,
      )}
      focusable
      debugName={props.debugName}
      onPress={props.onPress}
      onLongPress={props.onLongPress}
    >
      <View class="flex-row items-center gap-2">
        {props.leading}
        <View class="flex-col">
          <Text class="text-sm font-bold text-white">{props.title}</Text>
          {props.subtitle !== undefined && (
            <Text class="text-xs text-[#94a3b8]">{props.subtitle}</Text>
          )}
        </View>
      </View>
      {props.trailing}
    </View>
  );
}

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

export function Dialog(props: DialogProps) {
  return (
    <View class={cx("p-4 rounded-2xl bg-[#0f172a] flex-col gap-3", props.class)} debugName={props.debugName ?? "dialog"}>
      {props.title !== undefined && (
        <Text class="text-lg font-bold text-white">{props.title}</Text>
      )}
      {props.description !== undefined && (
        <Text class="text-sm text-[#cbd5e1]">{props.description}</Text>
      )}
      {props.children}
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

export function Modal(props: ModalProps) {
  return (
    <Show when={props.open}>
      <Portal>
        <View
          class={props.backdropClass ?? "w-full h-full bg-[#000000cc] items-center justify-center p-4"}
          debugName={props.debugName ?? "modal-backdrop"}
        >
          <View class={cx("p-4 rounded-2xl bg-[#0f172a] flex-col gap-3", props.class)}>
            {(props.title !== undefined || props.onClose !== undefined) && (
              <View class="flex-row items-center justify-between gap-4">
                {props.title !== undefined && (
                  <Text class="text-lg font-bold text-white">{props.title}</Text>
                )}
                {props.onClose !== undefined && (
                  <Button label="Close" variant="ghost" debugName="modal-close" onPress={props.onClose} />
                )}
              </View>
            )}
            {props.children}
          </View>
        </View>
      </Portal>
    </Show>
  );
}

export interface ToastProps {
  readonly open: boolean;
  readonly message: string;
  readonly tone?: "info" | "success" | "warn" | "danger";
  readonly actionLabel?: string;
  readonly onAction?: () => void;
  readonly onDismiss?: () => void;
  readonly debugName?: string;
}

export function Toast(props: ToastProps) {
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
        <View class={cx("px-4 py-2 rounded-xl flex-row items-center justify-between gap-3", bg)} debugName={props.debugName ?? "toast"} onPress={props.onDismiss}>
          <Text class="text-sm text-white">{props.message}</Text>
        </View>
      </Portal>
    </Show>
  );
}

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

export function ActionBar(props: ActionBarProps) {
  return (
    <View class={cx("px-3 py-2 bg-[#0f172a] flex-row items-center justify-around gap-2", props.class)} debugName={props.debugName ?? "action-bar"}>
      {props.actions.map((act) => (
        <Button
          label={act.label}
          variant={act.primary ? "primary" : "secondary"}
          disabled={act.disabled}
          debugName={act.debugName}
          onPress={act.onPress}
        />
      ))}
    </View>
  );
}
"#;

/// Embedded standalone dialect stub for `"perceus-ui/test"`.
const EMBEDDED_PERCEUS_UI_TEST: &str = r#"
export interface TestMountOptions {
  ports?: unknown;
}
"#;

/// Link an application module graph starting from `entry_path`.
pub fn link_module_graph(
    entry_path: &Path,
    packages_root: Option<&Path>,
    virtual_files: Option<&BTreeMap<PathBuf, String>>,
) -> LinkedProgram {
    let mut loader = GraphLoader {
        packages_root,
        virtual_files,
        norm_virtual: virtual_files.map(|vf| {
            vf.iter()
                .map(|(k, v)| (normalize_path(k), v.clone()))
                .collect()
        }),
        path_to_id: BTreeMap::new(),
        raw_modules: Vec::new(),
        edges: Vec::new(),
        visiting_stack: Vec::new(),
        diagnostics: Vec::new(),
    };

    let norm_entry = normalize_path(entry_path);
    let entry_id = loader.load_module(&norm_entry, None);
    let entry_module = entry_id.unwrap_or(0);

    if loader.raw_modules.is_empty() {
        return LinkedProgram {
            entry_module: 0,
            modules: Vec::new(),
            interfaces: Vec::new(),
            type_aliases: Vec::new(),
            const_enums: Vec::new(),
            ports: Vec::new(),
            buffers: Vec::new(),
            txs: Vec::new(),
            components: Vec::new(),
            helpers: Vec::new(),
            consts: Vec::new(),
            app: None,
            reachable_txs: BTreeSet::new(),
            reachable_ports: BTreeSet::new(),
            reachable_buffers: BTreeSet::new(),
            reachable_components: BTreeSet::new(),
            reachable_helpers: BTreeSet::new(),
            reachable_consts: BTreeSet::new(),
            diagnostics: loader.diagnostics,
        };
    }

    build_linked_program(
        entry_module,
        loader.raw_modules,
        &loader.edges,
        loader.diagnostics,
    )
}

struct RawLoadedModule {
    logical_path: String,
    resolved_key: PathBuf,
    ast: UiModuleAst,
}

#[derive(Clone, Debug)]
enum ResolvedSpecifier {
    BuiltinCore,
    Module(ModuleId),
}

struct GraphLoader<'a> {
    packages_root: Option<&'a Path>,
    virtual_files: Option<&'a BTreeMap<PathBuf, String>>,
    norm_virtual: Option<BTreeMap<PathBuf, String>>,
    path_to_id: BTreeMap<PathBuf, ModuleId>,
    raw_modules: Vec<RawLoadedModule>,
    edges: Vec<BTreeMap<String, ResolvedSpecifier>>,
    visiting_stack: Vec<(PathBuf, String)>,
    diagnostics: Vec<UiDiagnostic>,
}

impl<'a> GraphLoader<'a> {
    fn read_source(&self, path: &Path) -> Option<String> {
        if let Some(vf) = &self.norm_virtual
            && let Some(src) = vf.get(path)
        {
            return Some(src.clone());
        }
        if let Some(vf) = self.virtual_files
            && let Some(src) = vf.get(path)
        {
            return Some(src.clone());
        }
        std::fs::read_to_string(path).ok()
    }

    fn path_exists(&self, path: &Path) -> bool {
        if let Some(vf) = &self.norm_virtual
            && vf.contains_key(path)
        {
            return true;
        }
        if let Some(vf) = self.virtual_files
            && vf.contains_key(path)
        {
            return true;
        }
        path.is_file()
    }

    fn resolve_import_path(
        &self,
        from_file: &Path,
        spec: &str,
    ) -> Option<(PathBuf, Option<&'static str>)> {
        // Built-in package subpaths
        match spec {
            "perceus-ui/nav" => {
                if let Some(pkg) = self.packages_root {
                    for cand in [
                        pkg.join("perceus-ui/nav/index.tsx"),
                        pkg.join("perceus-ui/nav/index.ts"),
                    ] {
                        let n = normalize_path(&cand);
                        if self.path_exists(&n) {
                            return Some((n, None));
                        }
                    }
                }
                return Some((
                    PathBuf::from("<builtin>/perceus-ui/nav.tsx"),
                    Some(EMBEDDED_PERCEUS_UI_NAV),
                ));
            }
            "perceus-ui/kit" => {
                if let Some(pkg) = self.packages_root {
                    for cand in [
                        pkg.join("perceus-ui/kit/index.tsx"),
                        pkg.join("perceus-ui/kit/index.ts"),
                    ] {
                        let n = normalize_path(&cand);
                        if self.path_exists(&n) {
                            return Some((n, None));
                        }
                    }
                }
                return Some((
                    PathBuf::from("<builtin>/perceus-ui/kit.tsx"),
                    Some(EMBEDDED_PERCEUS_UI_KIT),
                ));
            }
            "perceus-ui/test" => {
                return Some((
                    PathBuf::from("<builtin>/perceus-ui/test.ts"),
                    Some(EMBEDDED_PERCEUS_UI_TEST),
                ));
            }
            _ => {}
        }

        if !spec.starts_with("./") && !spec.starts_with("../") && !spec.starts_with('/') {
            return None;
        }
        let base_dir = from_file.parent().unwrap_or_else(|| Path::new("."));
        let raw_target = if spec.starts_with('/') {
            PathBuf::from(spec)
        } else {
            base_dir.join(spec)
        };
        let norm_base = normalize_path(&raw_target);
        let candidates = [
            norm_base.clone(),
            with_added_ext(&norm_base, "tsx"),
            with_added_ext(&norm_base, "ts"),
            with_added_ext(&norm_base, "host.ts"),
            norm_base.join("index.tsx"),
            norm_base.join("index.ts"),
        ];
        for cand in candidates {
            if self.path_exists(&cand) {
                return Some((cand, None));
            }
        }
        None
    }

    fn load_module(
        &mut self,
        path: &Path,
        import_site: Option<(&UiSpan, &str)>,
    ) -> Option<ModuleId> {
        self.load_module_with_embedded(path, None, import_site)
    }

    fn load_module_with_embedded(
        &mut self,
        path: &Path,
        embedded: Option<&'static str>,
        import_site: Option<(&UiSpan, &str)>,
    ) -> Option<ModuleId> {
        // Check circular import stack (`PUI710`) BEFORE checking `path_to_id`!
        if let Some(cycle_idx) = self.visiting_stack.iter().position(|(p, _)| p == path) {
            let mut chain: Vec<String> = self.visiting_stack[cycle_idx..]
                .iter()
                .map(|(_, disp)| disp.clone())
                .collect();
            chain.push(path.to_string_lossy().into_owned());
            let cycle_str = chain.join(" -> ");
            let sp = import_site
                .map(|(s, _)| s.clone())
                .unwrap_or_else(|| UiSpan::point(path.to_string_lossy(), 1, 1));
            self.diagnostics.push(UiDiagnostic::error(
                "PUI710",
                sp,
                format!("Circular module import detected: {cycle_str}."),
                "Extract shared types, ports, or transactions into an acyclic leaf module.",
            ));
            return None;
        }

        if let Some(&existing) = self.path_to_id.get(path) {
            return Some(existing);
        }

        let logical_path = path.to_string_lossy().into_owned();
        let Some(source) = embedded
            .map(str::to_owned)
            .or_else(|| self.read_source(path))
        else {
            let sp = import_site
                .map(|(s, _)| s.clone())
                .unwrap_or_else(|| UiSpan::point(&logical_path, 1, 1));
            self.diagnostics.push(UiDiagnostic::error(
                "PUI720",
                sp,
                format!("Cannot resolve module '{logical_path}'."),
                "Check the relative module path and ensure a `.ts`, `.tsx`, or `.host.ts` file exists.",
            ));
            return None;
        };

        let is_host = is_host_filename(&logical_path);
        let ast = match parse_ui_module(&logical_path, &source, is_host) {
            Ok(ast) => ast,
            Err(diag) => {
                self.diagnostics.push(diag);
                return None;
            }
        };

        let mod_id = self.raw_modules.len();
        self.path_to_id.insert(path.to_path_buf(), mod_id);
        self.edges.push(BTreeMap::new());

        // Collect all static specifiers referenced by `import` and `export ... from`
        let mut specs: Vec<(String, Span)> = Vec::new();
        for imp in &ast.imports {
            specs.push((imp.specifier.clone(), imp.span));
        }
        for re in &ast.exports {
            specs.push((re.specifier.clone(), re.span));
        }

        self.raw_modules.push(RawLoadedModule {
            logical_path: logical_path.clone(),
            resolved_key: path.to_path_buf(),
            ast,
        });

        self.visiting_stack
            .push((path.to_path_buf(), logical_path.clone()));
        let mut resolved_edges = BTreeMap::new();
        for (spec, span) in specs {
            if resolved_edges.contains_key(&spec) {
                continue;
            }
            if spec == "perceus-ui" {
                resolved_edges.insert(spec, ResolvedSpecifier::BuiltinCore);
                continue;
            }
            let site_span = UiSpan::from_bytes(
                &logical_path,
                &self.raw_modules[mod_id].ast.source,
                span.start.byte_offset,
                span.end.byte_offset,
            );
            if let Some((target_path, emb)) = self.resolve_import_path(path, &spec) {
                if let Some(target_id) =
                    self.load_module_with_embedded(&target_path, emb, Some((&site_span, &spec)))
                {
                    resolved_edges.insert(spec, ResolvedSpecifier::Module(target_id));
                }
            } else {
                self.diagnostics.push(UiDiagnostic::error(
                    "PUI720",
                    site_span,
                    format!("Unsupported or unresolvable import specifier '{spec}'."),
                    "Use static relative imports (`./...`) or `perceus-ui` subpaths (`perceus-ui`, `perceus-ui/nav`, `perceus-ui/kit`).",
                ));
            }
        }
        let _ = self.visiting_stack.pop();
        self.edges[mod_id] = resolved_edges;
        Some(mod_id)
    }
}

fn is_host_filename(filename: &str) -> bool {
    let bytes = filename.as_bytes();
    bytes.len() >= 8 && bytes[bytes.len() - 8..].eq_ignore_ascii_case(b".host.ts")
}

fn with_added_ext(path: &Path, ext: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}

#[must_use]
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn mangle_sym(module_id: ModuleId, local_name: &str) -> String {
    let clean: String = local_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("__m{module_id}_{clean}")
}

#[allow(clippy::too_many_lines)]
fn build_linked_program(
    entry_module: ModuleId,
    raw_modules: Vec<RawLoadedModule>,
    edges: &[BTreeMap<String, ResolvedSpecifier>],
    mut diagnostics: Vec<UiDiagnostic>,
) -> LinkedProgram {
    let mut modules: Vec<LinkedModule> = raw_modules
        .into_iter()
        .enumerate()
        .map(|(id, rm)| {
            let _ = rm.resolved_key;
            LinkedModule {
                id,
                logical_path: rm.logical_path,
                ast: rm.ast,
                value_scope: BTreeMap::new(),
                type_scope: BTreeMap::new(),
                value_exports: BTreeMap::new(),
                type_exports: BTreeMap::new(),
            }
        })
        .collect();

    let mut interfaces = Vec::new();
    let mut type_aliases = Vec::new();
    let mut const_enums = Vec::new();
    let mut ports = Vec::new();
    let mut buffers = Vec::new();
    let mut txs = Vec::new();
    let mut components = Vec::new();
    let mut helpers = Vec::new();
    let mut consts = Vec::new();

    // Pass 1: Seed `import` bindings from `"perceus-ui"` first so construct recognition
    // (`tx(...)`, `port(...)`, `buffer(...)`, `defineApp(...)`) works under any import alias!
    for mod_id in 0..modules.len() {
        let mut core_values = BTreeMap::new();
        let mut core_types = BTreeMap::new();
        for imp in &modules[mod_id].ast.imports {
            if matches!(
                edges[mod_id].get(&imp.specifier),
                Some(ResolvedSpecifier::BuiltinCore)
            ) {
                for item in &imp.named {
                    if let Some(intr) = IntrinsicKind::from_perceus_ui_export(&item.imported) {
                        core_values.insert(item.local.clone(), ResolvedSymbol::Intrinsic(intr));
                    } else if matches!(
                        item.imported.as_str(),
                        "Focus"
                            | "Draft"
                            | "Fx"
                            | "Sub"
                            | "Slot"
                            | "Element"
                            | "AsyncData"
                            | "Result"
                            | "GestureEvent"
                    ) {
                        core_types.insert(
                            item.local.clone(),
                            ResolvedTypeRef::Builtin(item.imported.clone()),
                        );
                    }
                }
            }
        }
        modules[mod_id].value_scope.extend(core_values);
        modules[mod_id].type_scope.extend(core_types);
    }

    // Pass 2: Register own type & value declarations in every module, checking `PUI701`, `PUI720`, `PUI201`!
    let module_count = modules.len();
    for mod_id in 0..module_count {
        let is_host = modules[mod_id].ast.is_host;
        let logical_path = modules[mod_id].logical_path.clone();
        let source = modules[mod_id].ast.source.clone();
        let decls = modules[mod_id].ast.decls.clone();
        let local_export_pairs = modules[mod_id].ast.local_exports.clone();

        for decl in &decls {
            // Check dynamic `import()` / `eval` / `require` (`PUI720`) in all non-host modules
            if !is_host {
                check_dynamic_code_in_top_decl(
                    decl,
                    &logical_path,
                    &source,
                    &modules[mod_id].value_scope,
                    &mut diagnostics,
                );
            }

            match decl {
                UiTopDecl::Interface(iface) => {
                    let id = interfaces.len();
                    let mangled = mangle_sym(mod_id, &iface.name);
                    interfaces.push(LinkedInterface {
                        id,
                        module_id: mod_id,
                        local_name: iface.name.clone(),
                        mangled_name: mangled,
                        decl: iface.clone(),
                    });
                    let tref = ResolvedTypeRef::Interface(id);
                    modules[mod_id]
                        .type_scope
                        .insert(iface.name.clone(), tref.clone());
                    if iface.exported {
                        modules[mod_id]
                            .type_exports
                            .insert(iface.name.clone(), tref);
                    }
                }
                UiTopDecl::TypeAlias(ta) => {
                    let id = type_aliases.len();
                    let mangled = mangle_sym(mod_id, &ta.name);
                    type_aliases.push(LinkedTypeAlias {
                        id,
                        module_id: mod_id,
                        local_name: ta.name.clone(),
                        mangled_name: mangled,
                        decl: ta.clone(),
                    });
                    let tref = ResolvedTypeRef::TypeAlias(id);
                    modules[mod_id]
                        .type_scope
                        .insert(ta.name.clone(), tref.clone());
                    if ta.exported {
                        modules[mod_id].type_exports.insert(ta.name.clone(), tref);
                    }
                }
                UiTopDecl::ConstEnum(ce) => {
                    let id = const_enums.len();
                    let mangled = mangle_sym(mod_id, &ce.name);
                    const_enums.push(LinkedConstEnum {
                        id,
                        module_id: mod_id,
                        local_name: ce.name.clone(),
                        mangled_name: mangled,
                        decl: ce.clone(),
                    });
                    let tref = ResolvedTypeRef::ConstEnum(id);
                    let vsym = ResolvedSymbol::ConstEnum(mod_id, ce.name.clone());
                    modules[mod_id]
                        .type_scope
                        .insert(ce.name.clone(), tref.clone());
                    modules[mod_id]
                        .value_scope
                        .insert(ce.name.clone(), vsym.clone());
                    if ce.exported {
                        modules[mod_id].type_exports.insert(ce.name.clone(), tref);
                        modules[mod_id].value_exports.insert(ce.name.clone(), vsym);
                    }
                }
                UiTopDecl::RuntimeEnum {
                    name,
                    exported,
                    span,
                } => {
                    if !is_host {
                        let ui_sp = UiSpan::from_bytes(
                            &logical_path,
                            &source,
                            span.start.byte_offset,
                            span.end.byte_offset,
                        );
                        diagnostics.push(
                            UiDiagnostic::error(
                                "PUI701",
                                ui_sp.clone(),
                                format!(
                                    "Runtime `enum {name}` allocates a mutable module-level object."
                                ),
                                "Use `const enum` or a union of string literals instead.",
                            )
                            .with_fix(UiFixEdit {
                                description: "Convert runtime `enum` to `const enum`".to_owned(),
                                span: UiSpan::from_bytes(
                                    &logical_path,
                                    &source,
                                    span.start.byte_offset,
                                    span.start.byte_offset + if *exported { 11 } else { 4 },
                                ),
                                replacement: if *exported {
                                    "export const enum".to_owned()
                                } else {
                                    "const enum".to_owned()
                                },
                            }),
                        );
                    }
                }
                UiTopDecl::ClassDecl {
                    name,
                    exported: _,
                    span,
                } => {
                    if !is_host {
                        // Record in type scope as Builtin("class:<Name>") so PUI103 triggers if used in Model,
                        // and also emit PUI701 / PUI103 if instantiated at module top level.
                        modules[mod_id].type_scope.insert(
                            name.clone(),
                            ResolvedTypeRef::Builtin(format!("class:{name}")),
                        );
                        let _ = span;
                    }
                }
                UiTopDecl::Fn(f) => {
                    if is_host {
                        let sym = ResolvedSymbol::HostBinding(mod_id, f.name.clone());
                        modules[mod_id]
                            .value_scope
                            .insert(f.name.clone(), sym.clone());
                        if f.exported {
                            let exp_name = if f.is_default_export {
                                "default".to_owned()
                            } else {
                                f.name.clone()
                            };
                            modules[mod_id].value_exports.insert(exp_name, sym);
                        }
                    } else if stmts_contain_jsx(&f.body) {
                        let comp_id = components.len();
                        let mangled = mangle_sym(mod_id, &f.name);
                        components.push(LinkedComponent {
                            comp_id,
                            module_id: mod_id,
                            local_name: f.name.clone(),
                            mangled_name: mangled,
                            type_params: f.type_params.clone(),
                            params: f.params.clone(),
                            body: f.body.clone(),
                            span: f.span,
                        });
                        let sym = ResolvedSymbol::Component(comp_id);
                        modules[mod_id]
                            .value_scope
                            .insert(f.name.clone(), sym.clone());
                        if f.exported {
                            let exp_name = if f.is_default_export {
                                "default".to_owned()
                            } else {
                                f.name.clone()
                            };
                            modules[mod_id].value_exports.insert(exp_name, sym);
                        }
                    } else {
                        let helper_id = helpers.len();
                        let mangled = mangle_sym(mod_id, &f.name);
                        helpers.push(LinkedHelperFn {
                            helper_id,
                            module_id: mod_id,
                            local_name: f.name.clone(),
                            mangled_name: mangled,
                            type_params: f.type_params.clone(),
                            params: f.params.clone(),
                            ret_ty: f.ret_ty.clone(),
                            is_async: f.is_async,
                            is_generator: f.is_generator,
                            body: f.body.clone(),
                            span: f.span,
                        });
                        let sym = ResolvedSymbol::Helper(helper_id);
                        modules[mod_id]
                            .value_scope
                            .insert(f.name.clone(), sym.clone());
                        if f.exported {
                            let exp_name = if f.is_default_export {
                                "default".to_owned()
                            } else {
                                f.name.clone()
                            };
                            modules[mod_id].value_exports.insert(exp_name, sym);
                        }
                    }
                }
                UiTopDecl::Var(v) => {
                    if is_host {
                        for b in &v.bindings {
                            if let UiBindingPattern::Ident(bname, _) = &b.pattern {
                                // A `.host.ts` module may ALSO export `port(...)` declarations!
                                if v.kind == VarDeclKind::Const
                                    && let Some(init) = &b.init
                                    && let Some(port) = try_extract_port_decl(
                                        ports.len() as u16,
                                        mod_id,
                                        bname,
                                        init,
                                        &modules[mod_id].value_scope,
                                    )
                                {
                                    let pid = ports.len();
                                    ports.push(port);
                                    let sym = ResolvedSymbol::Port(pid);
                                    modules[mod_id]
                                        .value_scope
                                        .insert(bname.clone(), sym.clone());
                                    if v.exported {
                                        modules[mod_id].value_exports.insert(bname.clone(), sym);
                                    }
                                    continue;
                                }
                                let sym = ResolvedSymbol::HostBinding(mod_id, bname.clone());
                                modules[mod_id]
                                    .value_scope
                                    .insert(bname.clone(), sym.clone());
                                if v.exported {
                                    modules[mod_id].value_exports.insert(bname.clone(), sym);
                                }
                            }
                        }
                        continue;
                    }

                    // Application module: `let` and `var` are `PUI701` (or `PUI201` if `tx(...)`!)
                    if v.kind != VarDeclKind::Const {
                        for b in &v.bindings {
                            if let Some(init) = &b.init
                                && is_intrinsic_call(
                                    init,
                                    IntrinsicKind::Tx,
                                    &modules[mod_id].value_scope,
                                )
                            {
                                let sp = UiSpan::from_bytes(
                                    &logical_path,
                                    &source,
                                    v.span.start.byte_offset,
                                    v.span.end.byte_offset,
                                );
                                diagnostics.push(UiDiagnostic::error(
                                    "PUI201",
                                    sp,
                                    "A transaction `tx(...)` must be declared with `const` at module top level.",
                                    "Change `let`/`var` to `const`.",
                                ));
                                continue;
                            }
                        }
                        let kw_str = if v.kind == VarDeclKind::Let {
                            "let"
                        } else {
                            "var"
                        };
                        let sp = UiSpan::from_bytes(
                            &logical_path,
                            &source,
                            v.span.start.byte_offset,
                            v.span.end.byte_offset,
                        );
                        let kw_offset = if v.exported {
                            source[v.span.start.byte_offset..v.span.end.byte_offset]
                                .find(kw_str)
                                .map_or(v.span.start.byte_offset, |rel| {
                                    v.span.start.byte_offset + rel
                                })
                        } else {
                            v.span.start.byte_offset
                        };
                        diagnostics.push(
                            UiDiagnostic::error(
                                "PUI701",
                                sp,
                                format!("Application modules cannot have module-level mutable `{kw_str}` bindings."),
                                "Move mutable state into `Model`, component `local(...)`, or a top-level numeric `buffer(...)`, or use `const` for immutable constants.",
                            )
                            .with_fix(UiFixEdit {
                                description: format!("Replace `{kw_str}` with `const`"),
                                span: UiSpan::from_bytes(
                                    &logical_path,
                                    &source,
                                    kw_offset,
                                    kw_offset + kw_str.len(),
                                ),
                                replacement: "const".to_owned(),
                            }),
                        );
                        continue;
                    }

                    // `const` at module top level in an application module
                    for b in &v.bindings {
                        let UiBindingPattern::Ident(bname, _) = &b.pattern else {
                            let sp = UiSpan::from_bytes(
                                &logical_path,
                                &source,
                                b.span.start.byte_offset,
                                b.span.end.byte_offset,
                            );
                            diagnostics.push(UiDiagnostic::error(
                                "PUI701",
                                sp,
                                "Top-level destructuring bindings are not supported in application modules.",
                                "Declare explicit named `const` bindings.",
                            ));
                            continue;
                        };
                        let Some(init) = &b.init else {
                            continue;
                        };

                        // 1. `const name = tx((d: Draft<S>, ...args, fx?: Fx) => { ... })`
                        if is_intrinsic_call(init, IntrinsicKind::Tx, &modules[mod_id].value_scope)
                        {
                            match extract_tx_decl(
                                txs.len() as u16,
                                mod_id,
                                &logical_path,
                                &source,
                                bname,
                                init,
                            ) {
                                Ok(tx_decl) => {
                                    let tid = txs.len();
                                    txs.push(tx_decl);
                                    let sym = ResolvedSymbol::Tx(tid);
                                    modules[mod_id]
                                        .value_scope
                                        .insert(bname.clone(), sym.clone());
                                    if v.exported {
                                        modules[mod_id].value_exports.insert(bname.clone(), sym);
                                    }
                                }
                                Err(diag) => diagnostics.push(diag),
                            }
                            continue;
                        }

                        // 2. `const Port = port("cap", { ... })`
                        if is_intrinsic_call(
                            init,
                            IntrinsicKind::Port,
                            &modules[mod_id].value_scope,
                        ) {
                            if let Some(port_decl) = try_extract_port_decl(
                                ports.len() as u16,
                                mod_id,
                                bname,
                                init,
                                &modules[mod_id].value_scope,
                            ) {
                                let pid = ports.len();
                                ports.push(port_decl);
                                let sym = ResolvedSymbol::Port(pid);
                                modules[mod_id]
                                    .value_scope
                                    .insert(bname.clone(), sym.clone());
                                if v.exported {
                                    modules[mod_id].value_exports.insert(bname.clone(), sym);
                                }
                            } else {
                                let sp = UiSpan::from_bytes(
                                    &logical_path,
                                    &source,
                                    init.span().start.byte_offset,
                                    init.span().end.byte_offset,
                                );
                                diagnostics.push(UiDiagnostic::error(
                                    "SYNTAX",
                                    sp,
                                    "Malformed `port(capabilityName, { ... })` declaration.",
                                    "Pass a string literal capability name and an object of `command`, `request`, or `stream` members.",
                                ));
                            }
                            continue;
                        }

                        // 3. `const buf = buffer(Float32Array, 64)`
                        if is_intrinsic_call(
                            init,
                            IntrinsicKind::Buffer,
                            &modules[mod_id].value_scope,
                        ) {
                            match extract_buffer_decl(
                                buffers.len() as u16,
                                mod_id,
                                &logical_path,
                                &source,
                                bname,
                                init,
                                &modules[mod_id].value_scope,
                                &consts,
                            ) {
                                Ok(buf_decl) => {
                                    let bid = buffers.len();
                                    buffers.push(buf_decl);
                                    let sym = ResolvedSymbol::Buffer(bid);
                                    modules[mod_id]
                                        .value_scope
                                        .insert(bname.clone(), sym.clone());
                                    if v.exported {
                                        modules[mod_id].value_exports.insert(bname.clone(), sym);
                                    }
                                }
                                Err(diag) => diagnostics.push(diag),
                            }
                            continue;
                        }

                        // 4. `const app = defineApp({ ... })` (sometimes assigned then default-exported)
                        if is_intrinsic_call(
                            init,
                            IntrinsicKind::DefineApp,
                            &modules[mod_id].value_scope,
                        ) {
                            let cid = consts.len();
                            consts.push(LinkedConst {
                                const_id: cid,
                                module_id: mod_id,
                                local_name: bname.clone(),
                                mangled_name: mangle_sym(mod_id, bname),
                                ty: b.ty.clone(),
                                init: init.clone(),
                                span: b.span,
                            });
                            let sym = ResolvedSymbol::Const(cid);
                            modules[mod_id]
                                .value_scope
                                .insert(bname.clone(), sym.clone());
                            if v.exported {
                                modules[mod_id].value_exports.insert(bname.clone(), sym);
                            }
                            continue;
                        }

                        // 5. Arrow / function expression assigned to top-level `const`
                        if let Some((is_async, is_gen, tparams, params, ret_ty, body)) =
                            extract_callable_expr(init)
                        {
                            // Check if any nested `tx(...)` exists inside function body -> `PUI201`!
                            check_nested_tx_in_stmts(
                                &body,
                                &logical_path,
                                &source,
                                &modules[mod_id].value_scope,
                                &mut diagnostics,
                            );
                            if stmts_contain_jsx(&body) {
                                let comp_id = components.len();
                                components.push(LinkedComponent {
                                    comp_id,
                                    module_id: mod_id,
                                    local_name: bname.clone(),
                                    mangled_name: mangle_sym(mod_id, bname),
                                    type_params: tparams,
                                    params,
                                    body,
                                    span: b.span,
                                });
                                let sym = ResolvedSymbol::Component(comp_id);
                                modules[mod_id]
                                    .value_scope
                                    .insert(bname.clone(), sym.clone());
                                if v.exported {
                                    modules[mod_id].value_exports.insert(bname.clone(), sym);
                                }
                            } else {
                                let helper_id = helpers.len();
                                helpers.push(LinkedHelperFn {
                                    helper_id,
                                    module_id: mod_id,
                                    local_name: bname.clone(),
                                    mangled_name: mangle_sym(mod_id, bname),
                                    type_params: tparams,
                                    params,
                                    ret_ty,
                                    is_async,
                                    is_generator: is_gen,
                                    body,
                                    span: b.span,
                                });
                                let sym = ResolvedSymbol::Helper(helper_id);
                                modules[mod_id]
                                    .value_scope
                                    .insert(bname.clone(), sym.clone());
                                if v.exported {
                                    modules[mod_id].value_exports.insert(bname.clone(), sym);
                                }
                            }
                            continue;
                        }

                        // 6. `defineTheme(...)` or immutable constant / frozen / `readonly`-typed literal table
                        if is_intrinsic_call(
                            init,
                            IntrinsicKind::DefineTheme,
                            &modules[mod_id].value_scope,
                        ) || is_immutable_const_expr(init)
                            || is_readonly_typed_literal_table(b.ty.as_ref(), &source, init)
                        {
                            let cid = consts.len();
                            consts.push(LinkedConst {
                                const_id: cid,
                                module_id: mod_id,
                                local_name: bname.clone(),
                                mangled_name: mangle_sym(mod_id, bname),
                                ty: b.ty.clone(),
                                init: init.clone(),
                                span: b.span,
                            });
                            let sym = ResolvedSymbol::Const(cid);
                            modules[mod_id]
                                .value_scope
                                .insert(bname.clone(), sym.clone());
                            if v.exported {
                                modules[mod_id].value_exports.insert(bname.clone(), sym);
                            }
                        } else {
                            let sp = UiSpan::from_bytes(
                                &logical_path,
                                &source,
                                b.span.start.byte_offset,
                                b.span.end.byte_offset,
                            );
                            diagnostics.push(UiDiagnostic::error(
                                "PUI701",
                                sp,
                                format!("Top-level `const {bname}` holds a mutable object, array, or stateful value."),
                                "Move application state into `Model`, use `buffer(...)` for numeric workspaces, or freeze constant literal tables with `as const` / `Object.freeze(...)`.",
                            ));
                        }
                    }
                }
                UiTopDecl::DefaultExport { expr, .. } => {
                    if !is_host {
                        check_nested_tx_in_expr(
                            expr,
                            &logical_path,
                            &source,
                            &modules[mod_id].value_scope,
                            false,
                            &mut diagnostics,
                        );
                    }
                }
                UiTopDecl::Stmt(stmt) => {
                    if !is_host {
                        check_nested_tx_in_stmts(
                            std::slice::from_ref(stmt),
                            &logical_path,
                            &source,
                            &modules[mod_id].value_scope,
                            &mut diagnostics,
                        );
                    }
                }
            }

            if !is_host && let UiTopDecl::Fn(f) = decl {
                check_nested_tx_in_stmts(
                    &f.body,
                    &logical_path,
                    &source,
                    &modules[mod_id].value_scope,
                    &mut diagnostics,
                );
            }
        }

        // Apply `export { local as exported }` clauses
        for (local, exported, _) in local_export_pairs {
            if let Some(vs) = modules[mod_id].value_scope.get(&local).cloned() {
                modules[mod_id].value_exports.insert(exported.clone(), vs);
            }
            if let Some(ts) = modules[mod_id].type_scope.get(&local).cloned() {
                modules[mod_id].type_exports.insert(exported, ts);
            }
        }
    }

    // Pass 3: Propagate re-exports (`export * from`, `export { a as b } from`) to fixpoint,
    // then bind all cross-module `import` clauses into each module's `value_scope` & `type_scope`!
    for _ in 0..modules.len() + 1 {
        let mut changed = false;
        for mod_id in 0..modules.len() {
            let re_exports = modules[mod_id].ast.exports.clone();
            for re in re_exports {
                let Some(ResolvedSpecifier::Module(target_id)) = edges[mod_id].get(&re.specifier)
                else {
                    continue;
                };
                let target_id = *target_id;
                match &re.items {
                    None => {
                        let tv = modules[target_id].value_exports.clone();
                        let tt = modules[target_id].type_exports.clone();
                        if !re.is_type_only {
                            for (k, v) in tv {
                                if k != "default" && !modules[mod_id].value_exports.contains_key(&k)
                                {
                                    modules[mod_id].value_exports.insert(k, v);
                                    changed = true;
                                }
                            }
                        }
                        for (k, t) in tt {
                            if k != "default" && !modules[mod_id].type_exports.contains_key(&k) {
                                modules[mod_id].type_exports.insert(k, t);
                                changed = true;
                            }
                        }
                    }
                    Some(pairs) => {
                        for (src_name, dst_name, _) in pairs {
                            if src_name == "*" {
                                let ns = ResolvedSymbol::Namespace(target_id);
                                if !modules[mod_id].value_exports.contains_key(dst_name) {
                                    modules[mod_id].value_exports.insert(dst_name.clone(), ns);
                                    changed = true;
                                }
                                continue;
                            }
                            if !re.is_type_only
                                && let Some(v) =
                                    modules[target_id].value_exports.get(src_name).cloned()
                                && !modules[mod_id].value_exports.contains_key(dst_name)
                            {
                                modules[mod_id].value_exports.insert(dst_name.clone(), v);
                                changed = true;
                            }
                            if let Some(t) = modules[target_id].type_exports.get(src_name).cloned()
                                && !modules[mod_id].type_exports.contains_key(dst_name)
                            {
                                modules[mod_id].type_exports.insert(dst_name.clone(), t);
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    // Bind `import` declarations across modules
    for mod_id in 0..modules.len() {
        let is_host = modules[mod_id].ast.is_host;
        let logical_path = modules[mod_id].logical_path.clone();
        let source = modules[mod_id].ast.source.clone();
        let imports = modules[mod_id].ast.imports.clone();
        for imp in imports {
            let Some(ResolvedSpecifier::Module(target_id)) = edges[mod_id].get(&imp.specifier)
            else {
                continue;
            };
            let target_id = *target_id;
            if let Some((def_local, def_sp)) = &imp.default_binding {
                if let Some(vs) = modules[target_id].value_exports.get("default").cloned() {
                    if !is_host && matches!(vs, ResolvedSymbol::HostBinding(..)) {
                        let sp = UiSpan::from_bytes(
                            &logical_path,
                            &source,
                            def_sp.start.byte_offset,
                            def_sp.end.byte_offset,
                        );
                        diagnostics.push(UiDiagnostic::error(
                            "PUI701",
                            sp,
                            "An application module cannot import mutable host implementation bindings from a `.host.ts` module.",
                            "Import only `port(...)` declarations or types from `.host.ts` modules.",
                        ));
                    } else {
                        modules[mod_id].value_scope.insert(def_local.clone(), vs);
                    }
                }
                if let Some(ts) = modules[target_id].type_exports.get("default").cloned() {
                    modules[mod_id].type_scope.insert(def_local.clone(), ts);
                }
            }
            if let Some((ns_local, _)) = &imp.namespace_binding {
                modules[mod_id]
                    .value_scope
                    .insert(ns_local.clone(), ResolvedSymbol::Namespace(target_id));
            }
            for item in &imp.named {
                if !imp.is_type_only
                    && !item.is_type
                    && let Some(vs) = modules[target_id]
                        .value_exports
                        .get(&item.imported)
                        .cloned()
                {
                    if !is_host && matches!(vs, ResolvedSymbol::HostBinding(..)) {
                        let sp = UiSpan::from_bytes(
                            &logical_path,
                            &source,
                            item.span.start.byte_offset,
                            item.span.end.byte_offset,
                        );
                        diagnostics.push(UiDiagnostic::error(
                            "PUI701",
                            sp,
                            format!(
                                "Application module cannot import host implementation binding '{}'.",
                                item.imported
                            ),
                            "Import only `port(...)` declarations or types into application modules.",
                        ));
                    } else {
                        modules[mod_id].value_scope.insert(item.local.clone(), vs);
                    }
                }
                if let Some(ts) = modules[target_id].type_exports.get(&item.imported).cloned() {
                    modules[mod_id].type_scope.insert(item.local.clone(), ts);
                }
            }
        }
    }

    // Pass 4: Extract `defineApp({ init, view, subscriptions?, onError?, schema?, migrate? })` from entry module!
    let app = extract_app_entry(
        entry_module,
        &modules,
        &consts,
        &mut helpers,
        &mut components,
        &mut diagnostics,
    );

    let mut prog = LinkedProgram {
        entry_module,
        modules,
        interfaces,
        type_aliases,
        const_enums,
        ports,
        buffers,
        txs,
        components,
        helpers,
        consts,
        app,
        reachable_txs: BTreeSet::new(),
        reachable_ports: BTreeSet::new(),
        reachable_buffers: BTreeSet::new(),
        reachable_components: BTreeSet::new(),
        reachable_helpers: BTreeSet::new(),
        reachable_consts: BTreeSet::new(),
        diagnostics,
    };

    compute_reachability(&mut prog);
    prog
}

fn is_intrinsic_call(
    expr: &UiExpr,
    expected: IntrinsicKind,
    scope: &BTreeMap<String, ResolvedSymbol>,
) -> bool {
    if let UiExpr::Call { callee, .. } = expr.peel_parens()
        && let UiExpr::Ident(name, _) = callee.peel_parens()
    {
        return scope.get(name) == Some(&ResolvedSymbol::Intrinsic(expected));
    }
    false
}

fn try_extract_port_decl(
    port_id: u16,
    mod_id: ModuleId,
    local_name: &str,
    init: &UiExpr,
    scope: &BTreeMap<String, ResolvedSymbol>,
) -> Option<LinkedPort> {
    let UiExpr::Call {
        callee, args, span, ..
    } = init.peel_parens()
    else {
        return None;
    };
    let UiExpr::Ident(cname, _) = callee.peel_parens() else {
        return None;
    };
    if scope.get(cname) != Some(&ResolvedSymbol::Intrinsic(IntrinsicKind::Port)) {
        return None;
    }
    if args.len() != 2 {
        return None;
    }
    let UiCallArg::Expr(cap_expr) = &args[0] else {
        return None;
    };
    let UiExpr::String(capability, _) = cap_expr.peel_parens() else {
        return None;
    };
    let UiCallArg::Expr(obj_expr) = &args[1] else {
        return None;
    };
    let UiExpr::Object(props, _) = obj_expr.peel_parens() else {
        return None;
    };
    let mut members = Vec::new();
    for prop in props {
        let UiObjProp::KeyVal {
            key,
            value,
            span: p_span,
            ..
        } = prop
        else {
            continue;
        };
        let UiExpr::Call {
            callee: m_callee,
            type_args,
            ..
        } = value.peel_parens()
        else {
            continue;
        };
        let UiExpr::Ident(m_fn, _) = m_callee.peel_parens() else {
            continue;
        };
        let kind = match scope.get(m_fn) {
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Command)) => PortMemberKind::Command,
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Request)) => PortMemberKind::Request,
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Stream)) => PortMemberKind::Stream,
            _ => continue,
        };
        let (param_types, result_type) = match kind {
            PortMemberKind::Command => {
                let p = match type_args.first() {
                    Some(UiType::Tuple(ts, _)) => ts.clone(),
                    Some(single) => vec![single.clone()],
                    None => Vec::new(),
                };
                (p, None)
            }
            PortMemberKind::Request => {
                let p = match type_args.first() {
                    Some(UiType::Tuple(ts, _)) => ts.clone(),
                    Some(single) => vec![single.clone()],
                    None => Vec::new(),
                };
                let r = type_args.get(1).cloned();
                (p, r)
            }
            PortMemberKind::Stream => (Vec::new(), type_args.first().cloned()),
        };
        let op_index = members.len() as u16;
        members.push(PortMemberDecl {
            op_index,
            name: key.clone(),
            kind,
            param_types,
            result_type,
            span: *p_span,
        });
    }
    Some(LinkedPort {
        port_id,
        module_id: mod_id,
        local_name: local_name.to_owned(),
        mangled_name: mangle_sym(mod_id, local_name),
        capability: capability.clone(),
        members,
        span: *span,
    })
}

#[allow(clippy::too_many_arguments)]
fn extract_buffer_decl(
    buffer_id: u16,
    mod_id: ModuleId,
    logical_path: &str,
    source: &str,
    local_name: &str,
    init: &UiExpr,
    scope: &BTreeMap<String, ResolvedSymbol>,
    consts: &[LinkedConst],
) -> Result<LinkedBuffer, UiDiagnostic> {
    let UiExpr::Call { args, span, .. } = init.peel_parens() else {
        unreachable!();
    };
    let ui_sp = UiSpan::from_bytes(
        logical_path,
        source,
        span.start.byte_offset,
        span.end.byte_offset,
    );
    if args.len() != 2 {
        return Err(UiDiagnostic::error(
            "SYNTAX",
            ui_sp,
            "`buffer(TypedArrayConstructor, length)` requires 2 arguments.",
            "Write `buffer(Float32Array, 64)` with a typed-array constructor and a positive integer literal.",
        ));
    }
    let UiCallArg::Expr(ctor_e) = &args[0] else {
        return Err(UiDiagnostic::error(
            "SYNTAX",
            ui_sp,
            "Invalid typed-array constructor in `buffer(...)`.",
            "Use `Float32Array`, `Int32Array`, `Uint8Array`, etc.",
        ));
    };
    let elem_kind = match ctor_e.peel_parens() {
        UiExpr::Ident(n, _) => BufferElemKind::from_ctor_name(n),
        _ => None,
    }
    .ok_or_else(|| {
        UiDiagnostic::error(
            "SYNTAX",
            ui_sp.clone(),
            "Unsupported typed-array constructor in `buffer(...)`.",
            "Use one of `Float32Array`, `Float64Array`, `Int32Array`, `Uint32Array`, `Int16Array`, `Uint16Array`, `Int8Array`, `Uint8Array`, `Uint8ClampedArray`.",
        )
    })?;

    let UiCallArg::Expr(len_e) = &args[1] else {
        return Err(UiDiagnostic::error(
            "SYNTAX",
            ui_sp,
            "Invalid length argument in `buffer(...)`.",
            "Pass a positive integer literal length.",
        ));
    };
    let Some(length) = eval_const_nonneg_int(len_e, scope, consts) else {
        return Err(UiDiagnostic::error(
            "SYNTAX",
            ui_sp,
            "`buffer(...)` length must be a non-negative integer literal or constant.",
            "Pass a fixed integer length such as `buffer(Float32Array, 64)`.",
        ));
    };
    Ok(LinkedBuffer {
        buffer_id,
        module_id: mod_id,
        local_name: local_name.to_owned(),
        mangled_name: mangle_sym(mod_id, local_name),
        elem_kind,
        length,
        span: *span,
    })
}

fn eval_const_nonneg_int(
    expr: &UiExpr,
    scope: &BTreeMap<String, ResolvedSymbol>,
    consts: &[LinkedConst],
) -> Option<usize> {
    use crate::engine::compiler::ui::ast::BinaryOp;
    match expr.peel_parens() {
        UiExpr::Number(n, _, _) if *n >= 0.0 && n.fract() == 0.0 => Some(*n as usize),
        UiExpr::Ident(name, _) => {
            if let Some(ResolvedSymbol::Const(cid)) = scope.get(name) {
                return eval_const_nonneg_int(&consts[*cid].init, scope, consts);
            }
            None
        }
        UiExpr::Binary {
            op, left, right, ..
        } => {
            let l = eval_const_nonneg_int(left, scope, consts)?;
            let r = eval_const_nonneg_int(right, scope, consts)?;
            match op {
                BinaryOp::Add => l.checked_add(r),
                BinaryOp::Sub => l.checked_sub(r),
                BinaryOp::Mul => l.checked_mul(r),
                _ => None,
            }
        }
        _ => None,
    }
}

fn extract_tx_decl(
    tx_id: u16,
    mod_id: ModuleId,
    logical_path: &str,
    source: &str,
    local_name: &str,
    init: &UiExpr,
) -> Result<LinkedTx, UiDiagnostic> {
    let UiExpr::Call { args, span, .. } = init.peel_parens() else {
        unreachable!();
    };
    let ui_sp = UiSpan::from_bytes(
        logical_path,
        source,
        span.start.byte_offset,
        span.end.byte_offset,
    );
    if args.len() != 1 {
        return Err(UiDiagnostic::error(
            "SYNTAX",
            ui_sp,
            "`tx(...)` expects a single function argument `(draft: Draft<S>, ...args, fx?: Fx) => { ... }`.",
            "Pass one arrow or function expression to `tx(...)`.",
        ));
    }
    let UiCallArg::Expr(fn_expr) = &args[0] else {
        return Err(UiDiagnostic::error(
            "SYNTAX",
            ui_sp,
            "Spread arguments are not supported in `tx(...)`.",
            "Pass a single arrow function to `tx(...)`.",
        ));
    };
    let Some((is_async, is_gen, _, mut params, _, body)) = extract_callable_expr(fn_expr) else {
        return Err(UiDiagnostic::error(
            "SYNTAX",
            ui_sp,
            "`tx(...)` argument must be an arrow or function expression.",
            "Write `tx((d: Draft<Model>) => { ... })`.",
        ));
    };
    if is_async || is_gen {
        return Err(UiDiagnostic::error(
            "PUI211",
            ui_sp,
            "Transactions cannot be `async` or generator functions.",
            "Keep the transaction synchronous and perform asynchronous work via `fx.request(...)` on a port.",
        ));
    }
    if params.is_empty() {
        return Err(UiDiagnostic::error(
            "SYNTAX",
            ui_sp,
            "`tx(...)` requires at least its first `draft: Draft<T>` parameter.",
            "Add `d: Draft<Model>` as the first parameter.",
        ));
    }

    let draft_param = params.remove(0);
    // Check if last parameter has type `Fx`
    let fx_param = if params.last().is_some_and(is_fx_param) {
        let last = params.pop().expect("checked");
        last.ident_name().map(str::to_owned)
    } else {
        None
    };

    let stable_key = format!("{logical_path}::{local_name}");
    Ok(LinkedTx {
        tx_id,
        stable_key,
        module_id: mod_id,
        local_name: local_name.to_owned(),
        mangled_name: mangle_sym(mod_id, local_name),
        draft_param,
        arg_params: params,
        fx_param,
        is_async,
        body,
        span: *span,
    })
}

fn is_fx_param(param: &UiParam) -> bool {
    match &param.ty {
        Some(UiType::Ref { name, .. }) => name == "Fx" || name.ends_with(".Fx"),
        _ => param.ident_name() == Some("fx"),
    }
}

#[allow(clippy::type_complexity)]
fn extract_callable_expr(
    expr: &UiExpr,
) -> Option<(
    bool,
    bool,
    Vec<String>,
    Vec<UiParam>,
    Option<UiType>,
    Vec<UiStmt>,
)> {
    match expr.peel_parens() {
        UiExpr::Arrow {
            is_async,
            type_params,
            params,
            ret_ty,
            body,
            span,
        } => {
            let stmts = match body {
                UiArrowBody::Block(b) => b.clone(),
                UiArrowBody::Expr(e) => vec![UiStmt::Return(Some((**e).clone()), *span)],
            };
            Some((
                *is_async,
                false,
                type_params.clone(),
                params.clone(),
                ret_ty.clone(),
                stmts,
            ))
        }
        UiExpr::FnExpr {
            is_async,
            is_generator,
            params,
            ret_ty,
            body,
            ..
        } => Some((
            *is_async,
            *is_generator,
            Vec::new(),
            params.clone(),
            ret_ty.clone(),
            body.clone(),
        )),
        _ => None,
    }
}

fn is_immutable_const_expr(expr: &UiExpr) -> bool {
    match expr.peel_parens() {
        UiExpr::Null(_)
        | UiExpr::Undefined(_)
        | UiExpr::Bool(..)
        | UiExpr::Number(..)
        | UiExpr::String(..)
        | UiExpr::Ident(..) => true,
        UiExpr::Template { parts, .. } => parts.iter().all(|(e, _)| is_immutable_const_expr(e)),
        UiExpr::Unary {
            op, expr: inner, ..
        } => {
            !matches!(op, crate::engine::compiler::ui::ast::UnaryOp::Delete)
                && is_immutable_const_expr(inner)
        }
        UiExpr::Binary { left, right, .. } => {
            is_immutable_const_expr(left) && is_immutable_const_expr(right)
        }
        UiExpr::Cond {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            is_immutable_const_expr(cond)
                && is_immutable_const_expr(then_expr)
                && is_immutable_const_expr(else_expr)
        }
        UiExpr::TypeAs {
            expr: inner,
            is_const: true,
            ..
        } => is_literal_table(inner),
        UiExpr::Call { callee, args, .. } => {
            if let UiExpr::Member { object, prop, .. } = callee.peel_parens()
                && let UiExpr::Ident(obj_name, _) = object.peel_parens()
                && obj_name == "Object"
                && prop == "freeze"
                && args.len() == 1
                && let UiCallArg::Expr(inner) = &args[0]
            {
                return is_literal_table(inner);
            }
            false
        }
        _ => false,
    }
}

fn is_readonly_typed_literal_table(ty: Option<&UiType>, source: &str, init: &UiExpr) -> bool {
    let Some(t) = ty else {
        return false;
    };
    let is_ro_type = match t {
        UiType::Ref { name, .. } if matches!(name.as_str(), "Readonly" | "ReadonlyArray") => true,
        _ => {
            let sp = t.span();
            source
                .get(sp.start.byte_offset..sp.end.byte_offset)
                .is_some_and(|raw| raw.trim_start().starts_with("readonly"))
        }
    };
    is_ro_type && is_literal_table(init)
}

fn is_literal_table(expr: &UiExpr) -> bool {
    match expr.peel_parens() {
        UiExpr::Array(elems, _) => elems.iter().all(|el| match el {
            crate::engine::compiler::ui::ast::UiArrayElem::Expr(e) => {
                is_immutable_const_expr(e) || is_literal_table(e)
            }
            _ => false,
        }),
        UiExpr::Object(props, _) => props.iter().all(|p| match p {
            UiObjProp::KeyVal { value, .. } => {
                is_immutable_const_expr(value) || is_literal_table(value)
            }
            _ => false,
        }),
        other => is_immutable_const_expr(other),
    }
}

pub fn stmts_contain_jsx(stmts: &[UiStmt]) -> bool {
    stmts.iter().any(stmt_contains_jsx)
}

fn stmt_contains_jsx(stmt: &UiStmt) -> bool {
    match stmt {
        UiStmt::Block(s, _) => stmts_contain_jsx(s),
        UiStmt::Return(Some(e), _) | UiStmt::Expr(e, _) => expr_contains_jsx(e),
        UiStmt::Var { decls, .. } => decls
            .iter()
            .any(|d| d.init.as_ref().is_some_and(expr_contains_jsx)),
        UiStmt::If {
            then_branch,
            else_branch,
            ..
        } => {
            stmt_contains_jsx(then_branch) || else_branch.as_deref().is_some_and(stmt_contains_jsx)
        }
        UiStmt::Switch { cases, .. } => cases.iter().any(|c| stmts_contain_jsx(&c.stmts)),
        _ => false,
    }
}

fn expr_contains_jsx(expr: &UiExpr) -> bool {
    match expr.peel_parens() {
        UiExpr::Jsx(_) => true,
        UiExpr::Cond {
            then_expr,
            else_expr,
            ..
        } => expr_contains_jsx(then_expr) || expr_contains_jsx(else_expr),
        UiExpr::Binary { left, right, .. } => expr_contains_jsx(left) || expr_contains_jsx(right),
        _ => false,
    }
}

fn check_dynamic_code_in_top_decl(
    decl: &UiTopDecl,
    file: &str,
    source: &str,
    _scope: &BTreeMap<String, ResolvedSymbol>,
    diags: &mut Vec<UiDiagnostic>,
) {
    match decl {
        UiTopDecl::Fn(f) => check_dynamic_in_stmts(&f.body, file, source, diags),
        UiTopDecl::Var(v) => {
            for b in &v.bindings {
                if let Some(init) = &b.init {
                    check_dynamic_in_expr(init, file, source, diags);
                }
            }
        }
        UiTopDecl::DefaultExport { expr, .. } => check_dynamic_in_expr(expr, file, source, diags),
        UiTopDecl::Stmt(s) => check_dynamic_in_stmts(std::slice::from_ref(s), file, source, diags),
        _ => {}
    }
}

fn check_dynamic_in_stmts(
    stmts: &[UiStmt],
    file: &str,
    source: &str,
    diags: &mut Vec<UiDiagnostic>,
) {
    for stmt in stmts {
        match stmt {
            UiStmt::Block(b, _) => check_dynamic_in_stmts(b, file, source, diags),
            UiStmt::Var { decls, .. } => {
                for d in decls {
                    if let Some(e) = &d.init {
                        check_dynamic_in_expr(e, file, source, diags);
                    }
                }
            }
            UiStmt::Expr(e, _) | UiStmt::Return(Some(e), _) | UiStmt::Throw(e, _) => {
                check_dynamic_in_expr(e, file, source, diags);
            }
            UiStmt::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                check_dynamic_in_expr(cond, file, source, diags);
                check_dynamic_in_stmts(std::slice::from_ref(then_branch), file, source, diags);
                if let Some(el) = else_branch {
                    check_dynamic_in_stmts(std::slice::from_ref(el), file, source, diags);
                }
            }
            UiStmt::Switch { disc, cases, .. } => {
                check_dynamic_in_expr(disc, file, source, diags);
                for c in cases {
                    if let Some(t) = &c.test {
                        check_dynamic_in_expr(t, file, source, diags);
                    }
                    check_dynamic_in_stmts(&c.stmts, file, source, diags);
                }
            }
            UiStmt::For {
                init,
                cond,
                update,
                body,
                ..
            } => {
                if let Some(fi) = init {
                    match &**fi {
                        crate::engine::compiler::ui::ast::UiForInit::Var { decls, .. } => {
                            for d in decls {
                                if let Some(e) = &d.init {
                                    check_dynamic_in_expr(e, file, source, diags);
                                }
                            }
                        }
                        crate::engine::compiler::ui::ast::UiForInit::Expr(e) => {
                            check_dynamic_in_expr(e, file, source, diags);
                        }
                    }
                }
                if let Some(c) = cond {
                    check_dynamic_in_expr(c, file, source, diags);
                }
                if let Some(u) = update {
                    check_dynamic_in_expr(u, file, source, diags);
                }
                check_dynamic_in_stmts(std::slice::from_ref(body), file, source, diags);
            }
            UiStmt::ForOf { iterable, body, .. } => {
                check_dynamic_in_expr(iterable, file, source, diags);
                check_dynamic_in_stmts(std::slice::from_ref(body), file, source, diags);
            }
            UiStmt::ForIn { object, body, .. } => {
                check_dynamic_in_expr(object, file, source, diags);
                check_dynamic_in_stmts(std::slice::from_ref(body), file, source, diags);
            }
            UiStmt::While { cond, body, .. } | UiStmt::DoWhile { body, cond, .. } => {
                check_dynamic_in_expr(cond, file, source, diags);
                check_dynamic_in_stmts(std::slice::from_ref(body), file, source, diags);
            }
            UiStmt::Try {
                try_block,
                catch_block,
                finally_block,
                ..
            } => {
                check_dynamic_in_stmts(try_block, file, source, diags);
                if let Some(cb) = catch_block {
                    check_dynamic_in_stmts(cb, file, source, diags);
                }
                if let Some(fb) = finally_block {
                    check_dynamic_in_stmts(fb, file, source, diags);
                }
            }
            UiStmt::Fn(f) => check_dynamic_in_stmts(&f.body, file, source, diags),
            _ => {}
        }
    }
}

fn check_dynamic_in_expr(expr: &UiExpr, file: &str, source: &str, diags: &mut Vec<UiDiagnostic>) {
    match expr {
        UiExpr::DynamicImport { span, .. } => {
            diags.push(UiDiagnostic::error(
                "PUI720",
                UiSpan::from_bytes(file, source, span.start.byte_offset, span.end.byte_offset),
                "Dynamic `import()` is not supported in Perceus-UI.",
                "Use static ESM `import ... from \"...\"` at the top of the module.",
            ));
        }
        UiExpr::Call {
            callee, args, span, ..
        } => {
            if let UiExpr::Ident(name, _) = callee.peel_parens()
                && matches!(name.as_str(), "eval" | "require")
            {
                diags.push(UiDiagnostic::error(
                    "PUI720",
                    UiSpan::from_bytes(file, source, span.start.byte_offset, span.end.byte_offset),
                    format!("`{name}(...)` dynamic code loading is not supported in Perceus-UI."),
                    "Use static ESM `import` declarations.",
                ));
            }
            check_dynamic_in_expr(callee, file, source, diags);
            for a in args {
                match a {
                    UiCallArg::Expr(e) | UiCallArg::Spread(e, _) => {
                        check_dynamic_in_expr(e, file, source, diags);
                    }
                }
            }
        }
        UiExpr::New {
            callee, args, span, ..
        } => {
            if let UiExpr::Ident(name, _) = callee.peel_parens()
                && name == "Function"
            {
                diags.push(UiDiagnostic::error(
                    "PUI720",
                    UiSpan::from_bytes(file, source, span.start.byte_offset, span.end.byte_offset),
                    "`new Function(...)` dynamic code generation is not supported in Perceus-UI.",
                    "Write static functions or transactions.",
                ));
            }
            check_dynamic_in_expr(callee, file, source, diags);
            for a in args {
                match a {
                    UiCallArg::Expr(e) | UiCallArg::Spread(e, _) => {
                        check_dynamic_in_expr(e, file, source, diags);
                    }
                }
            }
        }
        UiExpr::Paren(e, _)
        | UiExpr::NonNull(e, _)
        | UiExpr::TypeAs { expr: e, .. }
        | UiExpr::Unary { expr: e, .. }
        | UiExpr::Update { expr: e, .. }
        | UiExpr::Member { object: e, .. } => check_dynamic_in_expr(e, file, source, diags),
        UiExpr::Index { object, index, .. } => {
            check_dynamic_in_expr(object, file, source, diags);
            check_dynamic_in_expr(index, file, source, diags);
        }
        UiExpr::Binary { left, right, .. }
        | UiExpr::Assign {
            target: left,
            value: right,
            ..
        } => {
            check_dynamic_in_expr(left, file, source, diags);
            check_dynamic_in_expr(right, file, source, diags);
        }
        UiExpr::Cond {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            check_dynamic_in_expr(cond, file, source, diags);
            check_dynamic_in_expr(then_expr, file, source, diags);
            check_dynamic_in_expr(else_expr, file, source, diags);
        }
        UiExpr::Array(elems, _) => {
            for el in elems {
                if let crate::engine::compiler::ui::ast::UiArrayElem::Expr(e)
                | crate::engine::compiler::ui::ast::UiArrayElem::Spread(e, _) = el
                {
                    check_dynamic_in_expr(e, file, source, diags);
                }
            }
        }
        UiExpr::Object(props, _) => {
            for p in props {
                match p {
                    UiObjProp::KeyVal { value, .. } | UiObjProp::Spread { expr: value, .. } => {
                        check_dynamic_in_expr(value, file, source, diags);
                    }
                    UiObjProp::Method { body, .. } => {
                        check_dynamic_in_stmts(body, file, source, diags);
                    }
                }
            }
        }
        UiExpr::Template { parts, .. } => {
            for (e, _) in parts {
                check_dynamic_in_expr(e, file, source, diags);
            }
        }
        UiExpr::Arrow { body, .. } => match body {
            UiArrowBody::Expr(e) => check_dynamic_in_expr(e, file, source, diags),
            UiArrowBody::Block(b) => check_dynamic_in_stmts(b, file, source, diags),
        },
        UiExpr::FnExpr { body, .. } => check_dynamic_in_stmts(body, file, source, diags),
        UiExpr::Seq(es, _) => {
            for e in es {
                check_dynamic_in_expr(e, file, source, diags);
            }
        }
        UiExpr::Jsx(j) => check_dynamic_in_jsx(j, file, source, diags),
        _ => {}
    }
}

fn check_dynamic_in_jsx(node: &UiJsxNode, file: &str, source: &str, diags: &mut Vec<UiDiagnostic>) {
    for attr in &node.attrs {
        match attr {
            UiJsxAttr::Named {
                value: UiJsxAttrValue::Expr(e, _),
                ..
            }
            | UiJsxAttr::Spread { expr: e, .. } => check_dynamic_in_expr(e, file, source, diags),
            UiJsxAttr::Named {
                value: UiJsxAttrValue::Jsx(j),
                ..
            } => check_dynamic_in_jsx(j, file, source, diags),
            _ => {}
        }
    }
    for ch in &node.children {
        match ch {
            UiJsxChild::Element(el) => check_dynamic_in_jsx(el, file, source, diags),
            UiJsxChild::Expr { expr, .. } => check_dynamic_in_expr(expr, file, source, diags),
            UiJsxChild::Text(..) => {}
        }
    }
}

fn check_nested_tx_in_stmts(
    stmts: &[UiStmt],
    file: &str,
    source: &str,
    scope: &BTreeMap<String, ResolvedSymbol>,
    diags: &mut Vec<UiDiagnostic>,
) {
    for stmt in stmts {
        match stmt {
            UiStmt::Block(b, _) => check_nested_tx_in_stmts(b, file, source, scope, diags),
            UiStmt::Var { decls, .. } => {
                for d in decls {
                    if let Some(e) = &d.init {
                        check_nested_tx_in_expr(e, file, source, scope, true, diags);
                    }
                }
            }
            UiStmt::Expr(e, _) | UiStmt::Return(Some(e), _) | UiStmt::Throw(e, _) => {
                check_nested_tx_in_expr(e, file, source, scope, true, diags);
            }
            UiStmt::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                check_nested_tx_in_expr(cond, file, source, scope, true, diags);
                check_nested_tx_in_stmts(
                    std::slice::from_ref(then_branch),
                    file,
                    source,
                    scope,
                    diags,
                );
                if let Some(el) = else_branch {
                    check_nested_tx_in_stmts(std::slice::from_ref(el), file, source, scope, diags);
                }
            }
            UiStmt::Fn(f) => check_nested_tx_in_stmts(&f.body, file, source, scope, diags),
            _ => {}
        }
    }
}

fn check_nested_tx_in_expr(
    expr: &UiExpr,
    file: &str,
    source: &str,
    scope: &BTreeMap<String, ResolvedSymbol>,
    inside_fn: bool,
    diags: &mut Vec<UiDiagnostic>,
) {
    let _ = inside_fn;
    if is_intrinsic_call(expr, IntrinsicKind::Tx, scope) {
        let sp = expr.span();
        diags.push(UiDiagnostic::error(
            "PUI201",
            UiSpan::from_bytes(file, source, sp.start.byte_offset, sp.end.byte_offset),
            "`tx(...)` must be declared with `const` at module top level so it receives a stable transaction id.",
            "Hoist `const myTx = tx(...)` to module top level.",
        ));
        return;
    }
    match expr {
        UiExpr::Call { callee, args, .. } => {
            check_nested_tx_in_expr(callee, file, source, scope, true, diags);
            for a in args {
                {
                    let (UiCallArg::Expr(e) | UiCallArg::Spread(e, _)) = a;
                    check_nested_tx_in_expr(e, file, source, scope, true, diags);
                }
            }
        }
        UiExpr::Object(props, _) => {
            for p in props {
                if let UiObjProp::KeyVal { value, .. } | UiObjProp::Spread { expr: value, .. } = p {
                    check_nested_tx_in_expr(value, file, source, scope, true, diags);
                }
            }
        }
        UiExpr::Arrow { body, .. } => match body {
            UiArrowBody::Expr(e) => check_nested_tx_in_expr(e, file, source, scope, true, diags),
            UiArrowBody::Block(b) => check_nested_tx_in_stmts(b, file, source, scope, diags),
        },
        UiExpr::Jsx(j) => {
            for attr in &j.attrs {
                if let UiJsxAttr::Named {
                    value: UiJsxAttrValue::Expr(e, _),
                    ..
                } = attr
                {
                    check_nested_tx_in_expr(e, file, source, scope, true, diags);
                }
            }
            for ch in &j.children {
                if let UiJsxChild::Expr { expr: e, .. } = ch {
                    check_nested_tx_in_expr(e, file, source, scope, true, diags);
                }
            }
        }
        _ => {}
    }
}

fn extract_app_entry(
    entry_mod: ModuleId,
    modules: &[LinkedModule],
    consts: &[LinkedConst],
    helpers: &mut Vec<LinkedHelperFn>,
    components: &mut Vec<LinkedComponent>,
    diags: &mut Vec<UiDiagnostic>,
) -> Option<LinkedAppEntry> {
    let m = &modules[entry_mod];
    let mut define_expr: Option<&UiExpr> = None;

    for decl in &m.ast.decls {
        if let UiTopDecl::DefaultExport { expr, .. } = decl {
            match expr.peel_parens() {
                UiExpr::Ident(name, _) => {
                    if let Some(ResolvedSymbol::Const(cid)) = m.value_scope.get(name) {
                        define_expr = Some(&consts[*cid].init);
                    }
                }
                other => define_expr = Some(other),
            }
        }
    }
    if define_expr.is_none()
        && let Some(ResolvedSymbol::Const(cid)) = m.value_exports.get("default")
    {
        define_expr = Some(&consts[*cid].init);
    }

    let Some(def_e) = define_expr else {
        diags.push(UiDiagnostic::error(
            "SYNTAX",
            UiSpan::point(&m.logical_path, 1, 1),
            "Entry module must have a default export `export default defineApp({ init, view, ... })`.",
            "Add `export default defineApp({ init, view });` at the bottom of the entry module.",
        ));
        return None;
    };

    if !is_intrinsic_call(def_e, IntrinsicKind::DefineApp, &m.value_scope) {
        let sp = def_e.span();
        diags.push(UiDiagnostic::error(
            "SYNTAX",
            UiSpan::from_bytes(
                &m.logical_path,
                &m.ast.source,
                sp.start.byte_offset,
                sp.end.byte_offset,
            ),
            "Default export of entry module must call `defineApp({ init, view, ... })`.",
            "Wrap the application descriptor with `defineApp({ init, view })`.",
        ));
        return None;
    }

    let UiExpr::Call { args, span, .. } = def_e.peel_parens() else {
        return None;
    };
    let Some(UiCallArg::Expr(cfg_expr)) = args.first() else {
        return None;
    };
    let UiExpr::Object(props, _) = cfg_expr.peel_parens() else {
        return None;
    };

    let mut init_sym = None;
    let mut view_sym = None;
    let mut subscriptions_sym = None;
    let mut on_error_sym = None;
    let mut explicit_schema = None;
    let mut migrate_sym = None;

    let mut resolve_or_synth = |key: &str, val: &UiExpr| -> Option<ResolvedSymbol> {
        if let UiExpr::Ident(name, _) = val.peel_parens() {
            return m.value_scope.get(name).cloned();
        }
        if let Some((is_async, is_gen, tparams, params, ret_ty, body)) = extract_callable_expr(val)
        {
            let synth_name = format!("__app_{key}");
            if stmts_contain_jsx(&body) {
                let cid = components.len();
                components.push(LinkedComponent {
                    comp_id: cid,
                    module_id: entry_mod,
                    local_name: synth_name.clone(),
                    mangled_name: mangle_sym(entry_mod, &synth_name),
                    type_params: tparams,
                    params,
                    body,
                    span: val.span(),
                });
                return Some(ResolvedSymbol::Component(cid));
            }
            let hid = helpers.len();
            helpers.push(LinkedHelperFn {
                helper_id: hid,
                module_id: entry_mod,
                local_name: synth_name.clone(),
                mangled_name: mangle_sym(entry_mod, &synth_name),
                type_params: tparams,
                params,
                ret_ty,
                is_async,
                is_generator: is_gen,
                body,
                span: val.span(),
            });
            return Some(ResolvedSymbol::Helper(hid));
        }
        None
    };

    for prop in props {
        let UiObjProp::KeyVal { key, value, .. } = prop else {
            continue;
        };
        match key.as_str() {
            "init" => init_sym = resolve_or_synth("init", value),
            "view" => view_sym = resolve_or_synth("view", value),
            "subscriptions" => subscriptions_sym = resolve_or_synth("subscriptions", value),
            "onError" => on_error_sym = resolve_or_synth("onError", value),
            "migrate" => migrate_sym = resolve_or_synth("migrate", value),
            "schema" => {
                if let UiExpr::Number(n, _, _) = value.peel_parens() {
                    explicit_schema = Some(*n as u64);
                }
            }
            _ => {}
        }
    }

    let (Some(init_sym), Some(view_sym)) = (init_sym, view_sym) else {
        diags.push(UiDiagnostic::error(
            "SYNTAX",
            UiSpan::from_bytes(
                &m.logical_path,
                &m.ast.source,
                span.start.byte_offset,
                span.end.byte_offset,
            ),
            "`defineApp` requires both `init` and `view` functions.",
            "Pass `{ init, view }` to `defineApp`.",
        ));
        return None;
    };

    Some(LinkedAppEntry {
        module_id: entry_mod,
        init_sym,
        view_sym,
        subscriptions_sym,
        on_error_sym,
        explicit_schema,
        migrate_sym,
        span: *span,
    })
}

fn compute_reachability(prog: &mut LinkedProgram) {
    let mut worklist: Vec<ResolvedSymbol> = Vec::new();
    if let Some(app) = &prog.app {
        worklist.push(app.init_sym.clone());
        worklist.push(app.view_sym.clone());
        if let Some(s) = &app.subscriptions_sym {
            worklist.push(s.clone());
        }
        if let Some(s) = &app.on_error_sym {
            worklist.push(s.clone());
        }
        if let Some(s) = &app.migrate_sym {
            worklist.push(s.clone());
        }
    } else {
        // When checking modules with errors before `defineApp`, mark all authored declarations reachable for full diagnostics!
        for i in 0..prog.txs.len() {
            worklist.push(ResolvedSymbol::Tx(i));
        }
        for i in 0..prog.components.len() {
            worklist.push(ResolvedSymbol::Component(i));
        }
        for i in 0..prog.helpers.len() {
            worklist.push(ResolvedSymbol::Helper(i));
        }
    }
    // Also mark exported transactions in entry module as reachable (e.g. `export const add = tx(...)` tested via `run(add, ...)`!)
    let entry_exports: Vec<ResolvedSymbol> = prog.modules[prog.entry_module]
        .value_exports
        .values()
        .cloned()
        .collect();
    for sym in entry_exports {
        if matches!(
            sym,
            ResolvedSymbol::Tx(_) | ResolvedSymbol::Buffer(_) | ResolvedSymbol::Port(_)
        ) {
            worklist.push(sym);
        }
    }

    while let Some(sym) = worklist.pop() {
        match sym {
            ResolvedSymbol::Tx(id) => {
                if prog.reachable_txs.insert(id) {
                    let mod_id = prog.txs[id].module_id;
                    let body = prog.txs[id].body.clone();
                    collect_refs_in_stmts(prog, mod_id, &body, &mut worklist);
                }
            }
            ResolvedSymbol::Port(id) => {
                prog.reachable_ports.insert(id);
            }
            ResolvedSymbol::Buffer(id) => {
                prog.reachable_buffers.insert(id);
            }
            ResolvedSymbol::Component(id) => {
                if prog.reachable_components.insert(id) {
                    let mod_id = prog.components[id].module_id;
                    let body = prog.components[id].body.clone();
                    collect_refs_in_stmts(prog, mod_id, &body, &mut worklist);
                }
            }
            ResolvedSymbol::Helper(id) => {
                if prog.reachable_helpers.insert(id) {
                    let mod_id = prog.helpers[id].module_id;
                    let body = prog.helpers[id].body.clone();
                    collect_refs_in_stmts(prog, mod_id, &body, &mut worklist);
                }
            }
            ResolvedSymbol::Const(id) => {
                if prog.reachable_consts.insert(id) {
                    let mod_id = prog.consts[id].module_id;
                    let init = prog.consts[id].init.clone();
                    collect_refs_in_expr(prog, mod_id, &init, &mut worklist);
                }
            }
            _ => {}
        }
    }
}

fn collect_refs_in_stmts(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    stmts: &[UiStmt],
    out: &mut Vec<ResolvedSymbol>,
) {
    for stmt in stmts {
        match stmt {
            UiStmt::Block(b, _) => collect_refs_in_stmts(prog, mod_id, b, out),
            UiStmt::Var { decls, .. } => {
                for d in decls {
                    if let Some(e) = &d.init {
                        collect_refs_in_expr(prog, mod_id, e, out);
                    }
                }
            }
            UiStmt::Expr(e, _) | UiStmt::Return(Some(e), _) | UiStmt::Throw(e, _) => {
                collect_refs_in_expr(prog, mod_id, e, out);
            }
            UiStmt::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                collect_refs_in_expr(prog, mod_id, cond, out);
                collect_refs_in_stmts(prog, mod_id, std::slice::from_ref(then_branch), out);
                if let Some(el) = else_branch {
                    collect_refs_in_stmts(prog, mod_id, std::slice::from_ref(el), out);
                }
            }
            UiStmt::Switch { disc, cases, .. } => {
                collect_refs_in_expr(prog, mod_id, disc, out);
                for c in cases {
                    if let Some(t) = &c.test {
                        collect_refs_in_expr(prog, mod_id, t, out);
                    }
                    collect_refs_in_stmts(prog, mod_id, &c.stmts, out);
                }
            }
            UiStmt::For {
                init,
                cond,
                update,
                body,
                ..
            } => {
                if let Some(fi) = init {
                    match &**fi {
                        crate::engine::compiler::ui::ast::UiForInit::Var { decls, .. } => {
                            for d in decls {
                                if let Some(e) = &d.init {
                                    collect_refs_in_expr(prog, mod_id, e, out);
                                }
                            }
                        }
                        crate::engine::compiler::ui::ast::UiForInit::Expr(e) => {
                            collect_refs_in_expr(prog, mod_id, e, out);
                        }
                    }
                }
                if let Some(c) = cond {
                    collect_refs_in_expr(prog, mod_id, c, out);
                }
                if let Some(u) = update {
                    collect_refs_in_expr(prog, mod_id, u, out);
                }
                collect_refs_in_stmts(prog, mod_id, std::slice::from_ref(body), out);
            }
            UiStmt::ForOf { iterable, body, .. } => {
                collect_refs_in_expr(prog, mod_id, iterable, out);
                collect_refs_in_stmts(prog, mod_id, std::slice::from_ref(body), out);
            }
            UiStmt::ForIn { object, body, .. } => {
                collect_refs_in_expr(prog, mod_id, object, out);
                collect_refs_in_stmts(prog, mod_id, std::slice::from_ref(body), out);
            }
            UiStmt::While { cond, body, .. } | UiStmt::DoWhile { body, cond, .. } => {
                collect_refs_in_expr(prog, mod_id, cond, out);
                collect_refs_in_stmts(prog, mod_id, std::slice::from_ref(body), out);
            }
            UiStmt::Try {
                try_block,
                catch_block,
                finally_block,
                ..
            } => {
                collect_refs_in_stmts(prog, mod_id, try_block, out);
                if let Some(cb) = catch_block {
                    collect_refs_in_stmts(prog, mod_id, cb, out);
                }
                if let Some(fb) = finally_block {
                    collect_refs_in_stmts(prog, mod_id, fb, out);
                }
            }
            UiStmt::Fn(f) => collect_refs_in_stmts(prog, mod_id, &f.body, out),
            _ => {}
        }
    }
}

fn collect_refs_in_expr(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    expr: &UiExpr,
    out: &mut Vec<ResolvedSymbol>,
) {
    match expr {
        UiExpr::Ident(name, _) => {
            if let Some(sym) = prog.resolve_value(mod_id, name) {
                out.push(sym);
            }
        }
        UiExpr::Member { object, prop, .. } => {
            if let Some(sym) = prog.resolve_member_symbol(mod_id, expr) {
                out.push(sym);
            } else {
                collect_refs_in_expr(prog, mod_id, object, out);
                let _ = prop;
            }
        }
        UiExpr::Index { object, index, .. } => {
            collect_refs_in_expr(prog, mod_id, object, out);
            collect_refs_in_expr(prog, mod_id, index, out);
        }
        UiExpr::Call { callee, args, .. } | UiExpr::New { callee, args, .. } => {
            collect_refs_in_expr(prog, mod_id, callee, out);
            for a in args {
                {
                    let (UiCallArg::Expr(e) | UiCallArg::Spread(e, _)) = a;
                    collect_refs_in_expr(prog, mod_id, e, out);
                }
            }
        }
        UiExpr::Paren(e, _)
        | UiExpr::NonNull(e, _)
        | UiExpr::TypeAs { expr: e, .. }
        | UiExpr::Unary { expr: e, .. }
        | UiExpr::Update { expr: e, .. } => collect_refs_in_expr(prog, mod_id, e, out),
        UiExpr::Binary { left, right, .. }
        | UiExpr::Assign {
            target: left,
            value: right,
            ..
        } => {
            collect_refs_in_expr(prog, mod_id, left, out);
            collect_refs_in_expr(prog, mod_id, right, out);
        }
        UiExpr::Cond {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            collect_refs_in_expr(prog, mod_id, cond, out);
            collect_refs_in_expr(prog, mod_id, then_expr, out);
            collect_refs_in_expr(prog, mod_id, else_expr, out);
        }
        UiExpr::Array(elems, _) => {
            for el in elems {
                if let crate::engine::compiler::ui::ast::UiArrayElem::Expr(e)
                | crate::engine::compiler::ui::ast::UiArrayElem::Spread(e, _) = el
                {
                    collect_refs_in_expr(prog, mod_id, e, out);
                }
            }
        }
        UiExpr::Object(props, _) => {
            for p in props {
                match p {
                    UiObjProp::KeyVal { value, .. } | UiObjProp::Spread { expr: value, .. } => {
                        collect_refs_in_expr(prog, mod_id, value, out);
                    }
                    UiObjProp::Method { body, .. } => {
                        collect_refs_in_stmts(prog, mod_id, body, out);
                    }
                }
            }
        }
        UiExpr::Template { parts, .. } => {
            for (e, _) in parts {
                collect_refs_in_expr(prog, mod_id, e, out);
            }
        }
        UiExpr::Arrow { body, .. } => match body {
            UiArrowBody::Expr(e) => collect_refs_in_expr(prog, mod_id, e, out),
            UiArrowBody::Block(b) => collect_refs_in_stmts(prog, mod_id, b, out),
        },
        UiExpr::FnExpr { body, .. } => collect_refs_in_stmts(prog, mod_id, body, out),
        UiExpr::Seq(es, _) => {
            for e in es {
                collect_refs_in_expr(prog, mod_id, e, out);
            }
        }
        UiExpr::Jsx(j) => collect_refs_in_jsx(prog, mod_id, j, out),
        _ => {}
    }
}

fn collect_refs_in_jsx(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    node: &UiJsxNode,
    out: &mut Vec<ResolvedSymbol>,
) {
    if let Some(tag) = &node.tag {
        if let Some((ns, member)) = tag.split_once('.') {
            if let Some(ResolvedSymbol::Namespace(tmod)) = prog.resolve_value(mod_id, ns)
                && let Some(sym) = prog.modules[tmod].value_exports.get(member).cloned()
            {
                out.push(sym);
            }
        } else if let Some(sym) = prog.resolve_value(mod_id, tag) {
            out.push(sym);
        }
    }
    for attr in &node.attrs {
        match attr {
            UiJsxAttr::Named {
                value: UiJsxAttrValue::Expr(e, _),
                ..
            }
            | UiJsxAttr::Spread { expr: e, .. } => collect_refs_in_expr(prog, mod_id, e, out),
            UiJsxAttr::Named {
                value: UiJsxAttrValue::Jsx(j),
                ..
            } => collect_refs_in_jsx(prog, mod_id, j, out),
            _ => {}
        }
    }
    for ch in &node.children {
        match ch {
            UiJsxChild::Element(el) => collect_refs_in_jsx(prog, mod_id, el, out),
            UiJsxChild::Expr { expr, .. } => collect_refs_in_expr(prog, mod_id, expr, out),
            UiJsxChild::Text(..) => {}
        }
    }
}
