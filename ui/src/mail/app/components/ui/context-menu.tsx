import * as React from "react"
import { createPortal } from "react-dom"
import * as ContextMenuPrimitive from "@radix-ui/react-context-menu"
import { Check, ChevronRight, Circle } from "lucide-react"

import { cn } from "../../lib/utils"
import { useMailPortalContainer } from "../../pane_scope"

const ContextMenu = ContextMenuPrimitive.Root

const ContextMenuTrigger = ContextMenuPrimitive.Trigger

const ContextMenuGroup = ContextMenuPrimitive.Group

const ContextMenuPortal = ContextMenuPrimitive.Portal

const ContextMenuSub = ContextMenuPrimitive.Sub

const ContextMenuRadioGroup = ContextMenuPrimitive.RadioGroup

const ContextMenuSubTrigger = React.forwardRef<
  React.ElementRef<typeof ContextMenuPrimitive.SubTrigger>,
  React.ComponentPropsWithoutRef<typeof ContextMenuPrimitive.SubTrigger> & {
    inset?: boolean
  }
>(({ className, inset, children, ...props }, ref) => (
  <ContextMenuPrimitive.SubTrigger
    ref={ref}
    className={cn(
      "flex cursor-default select-none items-center rounded-md px-2 py-1.5 text-sm outline-none focus:bg-surface-hover focus:text-foreground data-[state=open]:bg-surface-hover data-[state=open]:text-foreground",
      inset && "pl-8",
      className
    )}
    {...props}
  >
    {children}
    <ChevronRight className="ml-auto h-4 w-4" />
  </ContextMenuPrimitive.SubTrigger>
))
ContextMenuSubTrigger.displayName = ContextMenuPrimitive.SubTrigger.displayName

const ContextMenuSubContent = React.forwardRef<
  React.ElementRef<typeof ContextMenuPrimitive.SubContent>,
  React.ComponentPropsWithoutRef<typeof ContextMenuPrimitive.SubContent>
>(({ className, collisionBoundary, ...props }, ref) => {
  const portalContainer = useMailPortalContainer()
  return (
    <ContextMenuPortal container={portalContainer}>
      <ContextMenuPrimitive.SubContent
        ref={ref}
        collisionBoundary={collisionBoundary ?? portalContainer}
        className={cn(
          "mail-portal z-50 min-w-[8rem] overflow-hidden rounded-md border bg-popover p-1 text-popover-foreground shadow-md data-[state=open]:animate-in data-[state=closed]:animate-out data-[state=closed]:fade-out-0 data-[state=open]:fade-in-0 data-[state=closed]:zoom-out-95 data-[side=bottom]:slide-in-from-top-2 data-[side=left]:slide-in-from-right-2 data-[side=right]:slide-in-from-left-2 data-[side=top]:slide-in-from-bottom-2",
          className
        )}
        {...props}
      />
    </ContextMenuPortal>
  )
})
ContextMenuSubContent.displayName = ContextMenuPrimitive.SubContent.displayName

const ContextMenuContent = React.forwardRef<
  React.ElementRef<typeof ContextMenuPrimitive.Content>,
  React.ComponentPropsWithoutRef<typeof ContextMenuPrimitive.Content>
>(({ className, collisionBoundary, ...props }, ref) => {
  const portalContainer = useMailPortalContainer()
  return (
    <ContextMenuPortal container={portalContainer}>
      <ContextMenuPrimitive.Content
        ref={ref}
        collisionBoundary={collisionBoundary ?? portalContainer}
        className={cn(
          "mail-portal z-50 min-w-[8rem] overflow-hidden rounded-md border bg-popover p-1 text-popover-foreground shadow-md data-[state=open]:animate-in data-[state=closed]:animate-out data-[state=closed]:fade-out-0 data-[state=open]:fade-in-0 data-[state=closed]:zoom-out-95 data-[side=bottom]:slide-in-from-top-2 data-[side=left]:slide-in-from-right-2 data-[side=right]:slide-in-from-left-2 data-[side=top]:slide-in-from-bottom-2",
          className
        )}
        {...props}
      />
    </ContextMenuPortal>
  )
})
ContextMenuContent.displayName = ContextMenuPrimitive.Content.displayName

const ContextMenuItem = React.forwardRef<
  React.ElementRef<typeof ContextMenuPrimitive.Item>,
  React.ComponentPropsWithoutRef<typeof ContextMenuPrimitive.Item> & {
    inset?: boolean
  }
>(({ className, inset, ...props }, ref) => (
  <ContextMenuPrimitive.Item
    ref={ref}
    className={cn(
      "relative flex min-h-8 cursor-default select-none items-center rounded-md px-2 py-1.5 text-sm outline-none focus:bg-surface-hover focus:text-foreground data-[disabled]:pointer-events-none data-[disabled]:opacity-50",
      inset && "pl-8",
      className
    )}
    {...props}
  />
))
ContextMenuItem.displayName = ContextMenuPrimitive.Item.displayName

const ContextMenuCheckboxItem = React.forwardRef<
  React.ElementRef<typeof ContextMenuPrimitive.CheckboxItem>,
  React.ComponentPropsWithoutRef<typeof ContextMenuPrimitive.CheckboxItem> & {
    inset?: boolean
  }
>(({ className, children, checked, inset, ...props }, ref) => (
  <ContextMenuPrimitive.CheckboxItem
    ref={ref}
    checked={checked}
    className={cn(
      "relative flex min-h-8 cursor-default select-none items-center rounded-md py-1.5 pl-8 pr-2 text-sm outline-none focus:bg-surface-hover focus:text-foreground data-[disabled]:pointer-events-none data-[disabled]:opacity-50",
      inset && "pl-8",
      className
    )}
    {...props}
  >
    <span className="absolute left-2 flex h-3.5 w-3.5 items-center justify-center">
      <ContextMenuPrimitive.ItemIndicator>
        <Check className="h-4 w-4" />
      </ContextMenuPrimitive.ItemIndicator>
    </span>
    {children}
  </ContextMenuPrimitive.CheckboxItem>
))
ContextMenuCheckboxItem.displayName = ContextMenuPrimitive.CheckboxItem.displayName

const ContextMenuRadioItem = React.forwardRef<
  React.ElementRef<typeof ContextMenuPrimitive.RadioItem>,
  React.ComponentPropsWithoutRef<typeof ContextMenuPrimitive.RadioItem> & {
    inset?: boolean
  }
>(({ className, children, inset, ...props }, ref) => (
  <ContextMenuPrimitive.RadioItem
    ref={ref}
    className={cn(
      "relative flex min-h-8 cursor-default select-none items-center rounded-md py-1.5 pl-8 pr-2 text-sm outline-none focus:bg-surface-hover focus:text-foreground data-[disabled]:pointer-events-none data-[disabled]:opacity-50",
      inset && "pl-8",
      className
    )}
    {...props}
  >
    <span className="absolute left-2 flex h-3.5 w-3.5 items-center justify-center">
      <ContextMenuPrimitive.ItemIndicator>
        <Circle className="h-2 w-2 fill-current" />
      </ContextMenuPrimitive.ItemIndicator>
    </span>
    {children}
  </ContextMenuPrimitive.RadioItem>
))
ContextMenuRadioItem.displayName = ContextMenuPrimitive.RadioItem.displayName

const ContextMenuLabel = React.forwardRef<
  React.ElementRef<typeof ContextMenuPrimitive.Label>,
  React.ComponentPropsWithoutRef<typeof ContextMenuPrimitive.Label> & {
    inset?: boolean
  }
>(({ className, inset, ...props }, ref) => (
  <ContextMenuPrimitive.Label
    ref={ref}
    className={cn(
      "px-2 py-1.5 text-sm font-semibold text-foreground",
      inset && "pl-8",
      className
    )}
    {...props}
  />
))
ContextMenuLabel.displayName = ContextMenuPrimitive.Label.displayName

const ContextMenuSeparator = React.forwardRef<
  React.ElementRef<typeof ContextMenuPrimitive.Separator>,
  React.ComponentPropsWithoutRef<typeof ContextMenuPrimitive.Separator>
>(({ className, ...props }, ref) => (
  <ContextMenuPrimitive.Separator
    ref={ref}
    className={cn("-mx-1 my-1 h-px bg-border", className)}
    {...props}
  />
))
ContextMenuSeparator.displayName = ContextMenuPrimitive.Separator.displayName

const ContextMenuShortcut = ({ className, ...props }: React.HTMLAttributes<HTMLSpanElement>) => {
  return <span className={cn("ml-auto text-xs tracking-widest text-muted-foreground", className)} {...props} />
}
ContextMenuShortcut.displayName = "ContextMenuShortcut"

export interface MailFloatingContextMenuProps {
  /** Viewport client coordinates where the menu should open. */
  readonly x: number
  readonly y: number
  readonly onClose: () => void
  readonly ariaLabel?: string
  readonly className?: string
  /** Optional explicit fallback width/height before layout measurement (e.g. in jsdom). */
  readonly fallbackWidth?: number
  readonly fallbackHeight?: number
  /** Padding from container edges; defaults to 8px. */
  readonly edgePadding?: number
  readonly children: React.ReactNode
}

/**
 * Shared pointer-anchored floating menu surface for imperative Mail context menus (email rows,
 * sidebar folders/accounts, actions toolbar). Portals into `useMailPortalContainer()` so `contain:
 * layout paint` split panes never offset or clip the menu, and provides uniform Arrow/Home/End/
 * Escape/Tab keyboard navigation plus focus restoration.
 */
function MailFloatingContextMenu({
  x,
  y,
  onClose,
  ariaLabel,
  className,
  fallbackWidth,
  fallbackHeight,
  edgePadding = 8,
  children,
}: MailFloatingContextMenuProps) {
  const portalContainer = useMailPortalContainer()
  const menuRef = React.useRef<HTMLDivElement>(null)
  const returnFocusRef = React.useRef<HTMLElement | null>(null)
  const closedRef = React.useRef(false)
  const onCloseRef = React.useRef(onClose)
  onCloseRef.current = onClose

  const closeMenu = React.useCallback((restoreFocus: boolean) => {
    if (closedRef.current) return
    closedRef.current = true
    const prev = returnFocusRef.current
    returnFocusRef.current = null
    onCloseRef.current()
    if (restoreFocus && prev?.isConnected) prev.focus()
  }, [])

  const computeCoords = React.useCallback(
    (clientX: number, clientY: number, width: number, height: number) => {
      const bounds = portalContainer?.getBoundingClientRect()
      const relX = bounds ? clientX - bounds.left : clientX
      const relY = bounds ? clientY - bounds.top : clientY
      const maxW = portalContainer
        ? portalContainer.clientWidth || bounds?.width || window.innerWidth
        : window.innerWidth
      const maxH = portalContainer
        ? portalContainer.clientHeight || bounds?.height || window.innerHeight
        : window.innerHeight
      let left = relX
      let top = relY
      if (width > 0 && left + width > maxW - edgePadding) left = maxW - width - edgePadding
      if (height > 0 && top + height > maxH - edgePadding) top = maxH - height - edgePadding
      const minEdge = width > 0 || height > 0 ? edgePadding : 0
      if (left < minEdge) left = minEdge
      if (top < minEdge) top = minEdge
      return { left, top }
    },
    [portalContainer, edgePadding],
  )

  const [coords, setCoords] = React.useState(() =>
    computeCoords(x, y, fallbackWidth ?? 0, fallbackHeight ?? 0),
  )

  React.useLayoutEffect(() => {
    const el = menuRef.current
    const rect = el?.getBoundingClientRect()
    const w = rect && rect.width > 0 ? rect.width : (fallbackWidth ?? 0)
    const h = rect && rect.height > 0 ? rect.height : (fallbackHeight ?? 0)
    setCoords(computeCoords(x, y, w, h))
  }, [x, y, computeCoords, fallbackWidth, fallbackHeight])

  React.useEffect(() => {
    closedRef.current = false
    returnFocusRef.current =
      document.activeElement instanceof HTMLElement ? document.activeElement : null
    const first = menuRef.current?.querySelector<HTMLElement>(
      '[role="menuitem"]:not([disabled])',
    )
    first?.focus()
  }, [])

  React.useEffect(() => {
    const handleMouseDown = (event: MouseEvent) => {
      if (menuRef.current && !menuRef.current.contains(event.target as Node)) {
        closeMenu(false)
      }
    }
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault()
        closeMenu(true)
      }
    }
    document.addEventListener("mousedown", handleMouseDown)
    document.addEventListener("keydown", handleKeyDown)
    return () => {
      document.removeEventListener("mousedown", handleMouseDown)
      document.removeEventListener("keydown", handleKeyDown)
    }
  }, [closeMenu])

  const handleKeyDown = (event: React.KeyboardEvent<HTMLDivElement>) => {
    const items = Array.from(
      menuRef.current?.querySelectorAll<HTMLElement>('[role="menuitem"]:not([disabled])') ?? [],
    )
    if (event.key === "Escape" || event.key === "Tab") {
      event.preventDefault()
      event.stopPropagation()
      closeMenu(true)
      return
    }
    if (items.length === 0) return
    const currentIndex = items.indexOf(document.activeElement as HTMLElement)
    if (event.key === "ArrowDown") {
      event.preventDefault()
      items[currentIndex < 0 ? 0 : (currentIndex + 1) % items.length]?.focus()
    } else if (event.key === "ArrowUp") {
      event.preventDefault()
      items[currentIndex < 0 ? items.length - 1 : (currentIndex - 1 + items.length) % items.length]?.focus()
    } else if (event.key === "Home") {
      event.preventDefault()
      items[0]?.focus()
    } else if (event.key === "End") {
      event.preventDefault()
      items[items.length - 1]?.focus()
    }
  }

  return createPortal(
    <div className="mail-portal">
      <div
        className={portalContainer ? "absolute inset-0 z-40" : "fixed inset-0 z-40"}
        onClick={() => closeMenu(false)}
        onContextMenu={(event) => {
          event.preventDefault()
          closeMenu(false)
        }}
      />
      <div
        ref={menuRef}
        role="menu"
        aria-label={ariaLabel}
        onKeyDown={handleKeyDown}
        onContextMenu={(event) => event.preventDefault()}
        className={cn(
          portalContainer ? "absolute" : "fixed",
          "z-50 min-w-[160px] rounded-xl border border-border bg-popover py-1 text-popover-foreground shadow-xl outline-none",
          className,
        )}
        style={{ left: coords.left, top: coords.top }}
      >
        {children}
      </div>
    </div>,
    portalContainer ?? document.body,
  )
}

export {
  ContextMenu,
  ContextMenuTrigger,
  ContextMenuContent,
  ContextMenuItem,
  ContextMenuCheckboxItem,
  ContextMenuRadioItem,
  ContextMenuLabel,
  ContextMenuSeparator,
  ContextMenuShortcut,
  ContextMenuGroup,
  ContextMenuSub,
  ContextMenuSubContent,
  ContextMenuSubTrigger,
  ContextMenuRadioGroup,
  MailFloatingContextMenu,
}
