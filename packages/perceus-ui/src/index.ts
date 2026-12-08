/**
 * Perceus-UI v1 Public Surface API (`perceus-ui`).
 *
 * Matches docs/perceus-ui/programming-model.md.
 */

export type {
  AnyPortMemberDescriptor,
  AppConfig,
  AppDefinition,
  ArraySource,
  AsyncData,
  BaseElementProps,
  ButtonTrigger,
  CommandDescriptor,
  DeferProps,
  Draft,
  DraftArray,
  ErrorBoundaryProps,
  ErrorInfo,
  Focus,
  FocusArray,
  ForProps,
  Fx,
  GestureEvent,
  GestureThresholds,
  HitRect,
  ImageProps,
  IndexArrayProps,
  IndexNumericProps,
  IndexView,
  LocalRecord,
  LocalScalar,
  MatchProps,
  NumericWorkspace,
  NumericWorkspaceConstructor,
  Owned,
  PortCommand,
  PortDef,
  PortImplementation,
  PortRequest,
  PortSchema,
  PortStream,
  PortalProps,
  PuiElement,
  PuiHostUi,
  PuiMountedApp,
  PuiNode,
  RequestDescriptor,
  Result,
  ScrollProps,
  SelectOptions,
  ShowProps,
  Slot,
  SpriteProps,
  StreamDescriptor,
  StyleProps,
  Sub,
  SurfaceProps,
  SwipeDirection,
  SwitchProps,
  TextChild,
  TextInputProps,
  TextProps,
  ThemeConfig,
  Tx,
  TxTarget,
  TypedArrayInstance,
  UnwrapDraft,
  ViewProps,
} from "./types";

export { Fragment, jsx, jsxs, jsxDEV, type JSX } from "./jsx-runtime";

export {
  Defer,
  ErrorBoundary,
  For,
  Image,
  Index,
  Match,
  Portal,
  Scroll,
  Show,
  Sprite,
  Surface,
  Switch,
  Text,
  TextInput,
  View,
  __pui_boot,
  defineApp,
  local,
  tx,
} from "./kernel/runtime";

export { command, port, request, stream } from "./kernel/ports";

export {
  buffer,
  clone,
  count,
  cx,
  decode,
  defineTheme,
  encode,
  max,
  min,
  nextRandom,
  select,
  sum,
} from "./kernel/codecs";

// Also expose AOT kernel primitives (`__pui_*`) from the root package for compiler-emitted code
export {
  __pui_CAP_NUMS,
  __pui_CAP_STRS,
  __pui_LOC_NUMS,
  __pui_LOC_STRS,
  __pui_NODES,
  __pui_NUMS,
  __pui_allocInst,
  __pui_bindEvent,
  __pui_capNumBase,
  __pui_capStrBase,
  __pui_freeInst,
  __pui_locNumBase,
  __pui_locStrBase,
  __pui_markLocalDirty,
  __pui_nodeBase,
  __pui_numBase,
} from "./kernel/slots";

export {
  __pui_active,
  __pui_create,
  __pui_destroy,
  __pui_flushOps,
  __pui_focus,
  __pui_getFrameCost,
  __pui_image,
  __pui_insert,
  __pui_prop,
  __pui_remove,
  __pui_setOpEncoding,
  __pui_style,
  __pui_styleId,
  __pui_text,
} from "./kernel/host_ops";

export {
  __pui_dispatch,
  __pui_getDevMessages,
  __pui_readArgBool,
  __pui_readArgNum,
  __pui_readArgStr,
} from "./kernel/queue";

export {
  __pui_allocRegion,
  __pui_forReconcileNum,
  __pui_forReconcileStr,
  __pui_freeRegion,
  __pui_indexSync,
  __pui_markRowDirty,
  __pui_patchDirtyRows,
  __pui_showUpdate,
  __pui_switchUpdate,
} from "./kernel/lists";

export {
  __pui_subAfter,
  __pui_subBegin,
  __pui_subButton,
  __pui_subEnd,
  __pui_subEvery,
  __pui_subFrame,
  __pui_subListen,
  __pui_subTask,
} from "./kernel/timers_subs";

export { __pui_fxRequest, __pui_fxSend } from "./kernel/ports";
