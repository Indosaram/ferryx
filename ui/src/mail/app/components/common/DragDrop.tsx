import { useState, type DragEvent, type MouseEvent, type ReactNode } from "react";

interface DraggableEmailProps {
  emailId: string;
  children: ReactNode;
}

export function DraggableEmail({ emailId, children }: DraggableEmailProps) {
  const [dragging, setDragging] = useState(false);
  const [canDrag, setCanDrag] = useState(false);

  // A primary-button press arms the drag at once: the browser's own movement threshold already
  // tells a click from a drag, so no hold delay is needed (it made dragging feel broken).
  function handleMouseDown(e: MouseEvent) {
    if (e.button !== 0) return;
    setCanDrag(true);
  }

  function handleMouseUp() {
    if (!dragging) {
      setCanDrag(false);
    }
  }

  function handleDragStart(e: DragEvent) {
    if (!canDrag) {
      e.preventDefault();
      return;
    }
    e.dataTransfer.setData("text/plain", emailId);
    e.dataTransfer.effectAllowed = "move";
    setDragging(true);
  }

  function handleDragEnd() {
    setDragging(false);
    setCanDrag(false);
  }

  return (
    <div
      draggable={canDrag}
      onMouseDown={handleMouseDown}
      onMouseUp={handleMouseUp}
      onMouseLeave={handleMouseUp}
      onDragStart={handleDragStart}
      onDragEnd={handleDragEnd}
      className={dragging ? "opacity-50 cursor-grabbing" : canDrag ? "cursor-grab" : ""}
    >
      {children}
    </div>
  );
}

interface DropTargetFolderProps {
  folderId: string;
  onDrop: (emailId: string, targetFolderId: string) => void;
  children: ReactNode;
}

export function DropTargetFolder({ folderId, onDrop, children }: DropTargetFolderProps) {
  const [over, setOver] = useState(false);

  function handleDragOver(e: DragEvent) {
    e.preventDefault();
    e.dataTransfer.dropEffect = "move";
    setOver(true);
  }

  function handleDragLeave() {
    setOver(false);
  }

  function handleDrop(e: DragEvent) {
    e.preventDefault();
    setOver(false);
    const emailId = e.dataTransfer.getData("text/plain");
    if (emailId) {
      onDrop(emailId, folderId);
    }
  }

  return (
    <div
      onDragOver={handleDragOver}
      onDragLeave={handleDragLeave}
      onDrop={handleDrop}
      className={over ? "rounded-2xl bg-primary/10" : ""}
    >
      {children}
    </div>
  );
}
