import { createContext, useCallback, useContext, useState } from "react";

/**
 * "Versions per row" for the Version Map's wrapped layout. 0 is Auto: the map picks the row
 * length that shows the biggest thumbnails with the whole history on screen
 * (`VersionMapPanel`'s `chooseWrapCols`). Any other value is a **target**, not an exact count:
 * `wrapVersionMap` still picks each cut from 0.7x-1.3x of it, preferring a boundary no branch
 * crosses and a session break, so a row of "about 10" can come out 7 to 13.
 *
 * A context rather than the map's own localStorage read (cf. its wrap toggle) because the
 * setting lives in the Settings modal and the always-mounted map has to see the change live.
 * Same context-plus-localStorage shape as `legacyHistory.tsx`.
 */

const STORAGE_KEY = "krita-vc:map-row-length";

/** The choices offered. 0 = Auto. */
export const MAP_ROW_LENGTHS = [0, 6, 8, 10, 12, 16, 20] as const;
export type MapRowLength = (typeof MAP_ROW_LENGTHS)[number];

interface MapRowLengthValue {
  rowLength: MapRowLength;
  setRowLength: (n: MapRowLength) => void;
}

const MapRowLengthContext = createContext<MapRowLengthValue | null>(null);

function readInitial(): MapRowLength {
  if (typeof localStorage === "undefined") return 0;
  const n = Number(localStorage.getItem(STORAGE_KEY));
  return (MAP_ROW_LENGTHS as readonly number[]).includes(n) ? (n as MapRowLength) : 0;
}

export function MapRowLengthProvider({ children }: { children: React.ReactNode }) {
  const [rowLength, setState] = useState<MapRowLength>(readInitial);
  const setRowLength = useCallback((n: MapRowLength) => {
    setState(n);
    try {
      localStorage.setItem(STORAGE_KEY, String(n));
    } catch {
      // ignore (e.g. private mode): state still works for the session
    }
  }, []);
  return (
    <MapRowLengthContext.Provider value={{ rowLength, setRowLength }}>
      {children}
    </MapRowLengthContext.Provider>
  );
}

export function useMapRowLength(): MapRowLengthValue {
  const ctx = useContext(MapRowLengthContext);
  if (!ctx) throw new Error("useMapRowLength must be used within a MapRowLengthProvider");
  return ctx;
}
