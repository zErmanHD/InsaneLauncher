import { renderSwitch } from './ui'

const FESTIVE_KEY = 'insane.festive'

let unsaved: boolean | undefined

/** 1 December to 6 January. */
export function festiveSeason(date: Date): boolean {
  return date.getMonth() === 11 || (date.getMonth() === 0 && date.getDate() <= 6)
}

export function readFestive(): boolean {
  try {
    return unsaved ?? localStorage.getItem(FESTIVE_KEY) !== 'off'
  } catch {
    return unsaved ?? true
  }
}

export function writeFestive(on: boolean): void {
  try {
    if (on) localStorage.removeItem(FESTIVE_KEY)
    else localStorage.setItem(FESTIVE_KEY, 'off')
    unsaved = undefined
  } catch {
    unsaved = on
  }
}

function add(parent: HTMLElement, name: string): HTMLElement {
  const node = document.createElement('i')
  node.className = name
  parent.append(node)
  return node
}

function layer(id: string): HTMLElement {
  const root = document.createElement('div')
  root.id = id
  root.setAttribute('aria-hidden', 'true')
  return root
}

/** Flakes of `min` to `max` pixels; the larger, the nearer and the faster. */
function snow(parent: HTMLElement, count: number, min: number, max: number): void {
  const field = add(parent, 'festive-snow')
  for (let i = 0; i < count; i++) {
    const near = Math.random()
    const { style, classList } = add(field, 'festive-flake')
    const size = min + near * (max - min)
    const seconds = 90 / (size + 3) + Math.random() * 5
    // Only the large ones show a crystal's arms.
    if (size > 8) classList.add('crystal')
    style.left = `${Math.random() * 104 - 2}%`
    style.width = style.height = `${size}px`
    style.opacity = String(0.35 + near * 0.4)
    style.animationDuration = `${seconds}s, ${3 + Math.random() * 3}s`
    // Negative: the window opens with the snow already falling.
    style.animationDelay = `${-Math.random() * seconds}s, ${-Math.random() * 6}s`
    style.setProperty('--sway', `${8 + Math.random() * 22}px`)
  }
}

/** Behind the page: the city, Santa and the far snow. */
function scene(): HTMLElement {
  const root = layer('festive-scene')
  add(root, 'festive-city')
  add(root, 'festive-santa')
  snow(root, 34, 2, 5)
  return root
}

/** Over the page: the lights and a few near flakes. */
function front(): HTMLElement {
  const root = layer('festive')
  const lights = add(root, 'festive-lights')
  add(lights, 'festive-glow')
  add(lights, 'festive-glow')
  snow(root, 7, 5, 12)
  return root
}

/** Shows or removes the decorations. They hold still while the game or a task runs. */
export function applyFestive(busy: boolean): void {
  const on = readFestive() && festiveSeason(new Date())
  document.documentElement.classList.toggle('festive', on)
  document.documentElement.classList.toggle('festive-still', on && busy)
  const show = (id: string, parent: HTMLElement | null, make: () => HTMLElement) => {
    const shown = document.getElementById(id)
    if (!on) shown?.remove()
    else if (!shown) parent?.prepend(make())
  }
  // The frame is made anew with the interface's language, and its scene with it.
  show('festive-scene', document.getElementById('app-frame'), scene)
  show('festive', document.body, front)
}

export function renderFestiveControl(): string {
  return renderSwitch('launcher', 'festive', 'Christmas decorations', readFestive())
}
