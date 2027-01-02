import { cloneElement, Fragment, isValidElement, useCallback, useEffect, useRef, useState } from "react";
import {
  type AccessibilityActionEvent,
  Animated,
  PanResponder,
  StyleSheet,
  useWindowDimensions,
  View,
} from "react-native";

import { Icon } from "../../ui/Icon";
import { Text } from "../../ui/Text";
import { useTheme } from "../../ui/theme/ThemeProvider";
import { LARGE_TEXT, space } from "../../ui/tokens";
import type { SwipeableRowProps } from "./listTypes";

const SWIPE_ACTIVATE_PX = 10;
const THRESHOLD_PX = 80;
const MAX_OFFSET_PX = 160;
const SUPPRESS_TAP_MS = 250;
const RESET_DURATION_MS = 200;

interface AccessibilityActionChildProps {
  readonly accessibilityActions?: ReadonlyArray<{ readonly name: string; readonly label?: string }>;
  readonly onAccessibilityAction?: (event: AccessibilityActionEvent) => void;
}

/**
 * Horizontal swipe action wrapper for mail rows.
 */
export function SwipeableRow({
  children,
  disabled = false,
  onSwipeLeft,
  onSwipeRight,
  leftAction = "archive",
  rightAction = "read",
  leftLabel,
  rightLabel,
  leftIcon,
  rightIcon,
  testID,
}: SwipeableRowProps) {
  const { colors } = useTheme();
  const stacked = useWindowDimensions().fontScale >= LARGE_TEXT;

  const translateX = useRef(new Animated.Value(0)).current;
  const offsetRef = useRef(0);
  const swipingRef = useRef(false);
  const suppressTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const [suppressTap, setSuppressTap] = useState(false);
  const [activeOffset, setActiveOffset] = useState(0);

  const onSwipeLeftRef = useRef(onSwipeLeft);
  onSwipeLeftRef.current = onSwipeLeft;
  const onSwipeRightRef = useRef(onSwipeRight);
  onSwipeRightRef.current = onSwipeRight;

  useEffect(() => {
    return () => {
      if (suppressTimerRef.current !== null) {
        clearTimeout(suppressTimerRef.current);
        suppressTimerRef.current = null;
      }
    };
  }, []);

  const animateBack = useCallback(() => {
    offsetRef.current = 0;
    swipingRef.current = false;
    setActiveOffset(0);
    Animated.timing(translateX, {
      toValue: 0,
      duration: RESET_DURATION_MS,
      useNativeDriver: true,
    }).start();
  }, [translateX]);

  const armTapSuppression = useCallback(() => {
    setSuppressTap(true);
    if (suppressTimerRef.current !== null) {
      clearTimeout(suppressTimerRef.current);
    }
    suppressTimerRef.current = setTimeout(() => {
      suppressTimerRef.current = null;
      setSuppressTap(false);
    }, SUPPRESS_TAP_MS);
  }, []);

  const panResponder = useRef(
    PanResponder.create({
      onStartShouldSetPanResponder: () => false,
      onMoveShouldSetPanResponder: (_evt, gestureState) => {
        const { dx, dy } = gestureState;
        if (Math.abs(dy) > Math.abs(dx) && Math.abs(dy) >= SWIPE_ACTIVATE_PX) {
          return false;
        }
        if (Math.abs(dx) < SWIPE_ACTIVATE_PX) {
          return false;
        }
        if (dx < 0 && !onSwipeLeftRef.current) return false;
        if (dx > 0 && !onSwipeRightRef.current) return false;
        return true;
      },
      onPanResponderGrant: () => {
        swipingRef.current = true;
      },
      onPanResponderMove: (_evt, gestureState) => {
        let clamped = Math.max(-MAX_OFFSET_PX, Math.min(MAX_OFFSET_PX, gestureState.dx));
        if (!onSwipeRightRef.current && clamped > 0) clamped = 0;
        if (!onSwipeLeftRef.current && clamped < 0) clamped = 0;
        offsetRef.current = clamped;
        translateX.setValue(clamped);
        setActiveOffset(clamped);
      },
      onPanResponderRelease: () => {
        const finalOffset = offsetRef.current;
        const wasSwiping = swipingRef.current;
        animateBack();
        if (wasSwiping) {
          armTapSuppression();
        }
        if (finalOffset < -THRESHOLD_PX && onSwipeLeftRef.current) {
          onSwipeLeftRef.current();
        } else if (finalOffset > THRESHOLD_PX && onSwipeRightRef.current) {
          onSwipeRightRef.current();
        }
      },
      onPanResponderTerminate: () => {
        animateBack();
      },
    }),
  ).current;

  if (disabled || (!onSwipeLeft && !onSwipeRight)) {
    return <>{children}</>;
  }

  const resolvedLeftLabel = leftLabel ?? (leftAction === "delete" ? "Delete" : "Archive");
  const resolvedRightLabel = rightLabel ?? (rightAction === "unread" ? "Mark unread" : "Mark read");

  const resolvedLeftIcon = leftIcon ?? (leftAction === "delete" ? "delete" : "check");
  const resolvedRightIcon = rightIcon ?? (rightAction === "unread" ? "mail" : "check");

  const leftProgress = Math.min(1, Math.max(0, -activeOffset) / THRESHOLD_PX);
  const rightProgress = Math.min(1, Math.max(0, activeOffset) / THRESHOLD_PX);
  const leftCommitted = activeOffset < -THRESHOLD_PX;
  const rightCommitted = activeOffset > THRESHOLD_PX;

  const accessibilityActions: Array<{ name: string; label: string }> = [];
  if (onSwipeLeft) {
    accessibilityActions.push({ name: "swipeLeft", label: resolvedLeftLabel });
  }
  if (onSwipeRight) {
    accessibilityActions.push({ name: "swipeRight", label: resolvedRightLabel });
  }

  const handleAccessibilityAction = (event: AccessibilityActionEvent) => {
    if (event.nativeEvent.actionName === "swipeLeft") {
      onSwipeLeft?.();
    } else if (event.nativeEvent.actionName === "swipeRight") {
      onSwipeRight?.();
    }
  };

  const canAttachToChild = isValidElement<AccessibilityActionChildProps>(children) && children.type !== Fragment;
  const renderedChildren = canAttachToChild
    ? cloneElement(children, {
        accessibilityActions: children.props.accessibilityActions
          ? [...children.props.accessibilityActions, ...accessibilityActions]
          : accessibilityActions,
        onAccessibilityAction: (event: AccessibilityActionEvent) => {
          const actionName = event.nativeEvent.actionName;
          if (actionName === "swipeLeft" || actionName === "swipeRight") {
            handleAccessibilityAction(event);
          } else {
            children.props.onAccessibilityAction?.(event);
          }
        },
      })
    : children;

  return (
    <View
      testID={testID}
      style={styles.container}
      accessibilityActions={canAttachToChild ? undefined : accessibilityActions}
      onAccessibilityAction={canAttachToChild ? undefined : handleAccessibilityAction}
    >
      {onSwipeRight && activeOffset > 0 ? (
        <View
          testID={testID ? `${testID}-right-backdrop` : undefined}
          style={[
            StyleSheet.absoluteFill,
            styles.backdrop,
            styles.leftBackdrop,
            {
              backgroundColor: colors.success,
              opacity: rightCommitted ? 1 : 0.4 + rightProgress * 0.4,
            },
          ]}
        >
          <View
            style={[
              styles.badge,
              stacked && styles.badgeStacked,
              {
                opacity: 0.45 + rightProgress * 0.55,
                transform: [{ scale: 0.9 + rightProgress * 0.15 }],
              },
            ]}
          >
            <Icon name={resolvedRightIcon} size={20} color="onPrimary" />
            <Text variant="caption" color="onPrimary" numberOfLines={2}>
              {resolvedRightLabel}
            </Text>
          </View>
        </View>
      ) : null}

      {onSwipeLeft && activeOffset < 0 ? (
        <View
          testID={testID ? `${testID}-left-backdrop` : undefined}
          style={[
            StyleSheet.absoluteFill,
            styles.backdrop,
            styles.rightBackdrop,
            {
              backgroundColor: leftAction === "delete" ? colors.danger : colors.primary,
              opacity: leftCommitted ? 1 : 0.4 + leftProgress * 0.4,
            },
          ]}
        >
          <View
            style={[
              styles.badge,
              stacked && styles.badgeStacked,
              {
                opacity: 0.45 + leftProgress * 0.55,
                transform: [{ scale: 0.9 + leftProgress * 0.15 }],
              },
            ]}
          >
            <Icon name={resolvedLeftIcon} size={20} color={leftAction === "delete" ? "onDanger" : "onPrimary"} />
            <Text variant="caption" color={leftAction === "delete" ? "onDanger" : "onPrimary"} numberOfLines={2}>
              {resolvedLeftLabel}
            </Text>
          </View>
        </View>
      ) : null}

      <Animated.View
        {...panResponder.panHandlers}
        pointerEvents={suppressTap ? "none" : "auto"}
        style={{ transform: [{ translateX }] }}
      >
        {renderedChildren}
      </Animated.View>
    </View>
  );
}

const styles = StyleSheet.create({
  container: {
    position: "relative",
    overflow: "hidden",
  },
  backdrop: {
    justifyContent: "center",
    paddingHorizontal: space.l,
  },
  leftBackdrop: {
    alignItems: "flex-start",
  },
  rightBackdrop: {
    alignItems: "flex-end",
  },
  badge: {
    flexDirection: "row",
    alignItems: "center",
    gap: space.xs,
    maxWidth: 140,
  },
  badgeStacked: {
    flexDirection: "column",
    alignItems: "center",
  },
});
