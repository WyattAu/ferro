"""Generate tailwind-compat CSS for the utility classes ferro-web actually uses.

The web crate's markup uses Tailwind utility classes, but the project ships a
hand-written design CSS and no Tailwind pipeline - so flex/gap/padding classes
style nothing and the layout collapses into overlap. This maps the used
utilities to plain CSS (no Node toolchain needed).
"""

import re
import sys

classes = [c for c in open('/tmp/opencode/ferro-classes.txt').read().split() if c]

SPACE = {0: '0', 1: '0.25rem', 2: '0.5rem', 3: '0.75rem', 4: '1rem', 5: '1.25rem', 6: '1.5rem',
         8: '2rem', 10: '2.5rem', 12: '3rem', 16: '4rem', 20: '5rem', 24: '6rem'}
SIZES = {'0': '0', '1': '0.25rem', '2': '0.5rem', '3': '0.75rem', '4': '1rem', '5': '1.25rem',
         '6': '1.5rem', '8': '2rem', '10': '2.5rem', '12': '3rem', '16': '4rem',
         'full': '100%', 'screen': '100vh', 'auto': 'auto', '1/2': '50%'}
TEXT = {'xs': ('0.75rem', '1rem'), 'sm': ('0.875rem', '1.25rem'), 'base': ('1rem', '1.5rem'),
        'lg': ('1.125rem', '1.75rem'), 'xl': ('1.25rem', '1.75rem'), '2xl': ('1.5rem', '2rem'),
        '3xl': ('1.875rem', '2.25rem'), '4xl': ('2.25rem', '2.5rem')}
COLORS = {'white': '#fff', 'black': '#000', 'transparent': 'transparent',
          'gray-100': '#f3f4f6', 'gray-200': '#e5e7eb', 'gray-300': '#d1d5db', 'gray-400': '#9ca3af',
          'gray-500': '#6b7280', 'gray-600': '#4b5563', 'gray-700': '#374151', 'gray-800': '#1f2937',
          'gray-900': '#111827', 'orange-400': '#fb923c', 'orange-500': '#f97316',
          'orange-600': '#ea580c', 'red-500': '#ef4444', 'blue-600': '#2563eb',
          'green-500': '#22c55e', 'yellow-500': '#eab308'}
RADIUS = {'sm': '0.125rem', 'DEFAULT': '0.25rem', 'md': '0.375rem', 'lg': '0.5rem',
          'xl': '0.75rem', '2xl': '1rem', 'full': '9999px'}


def esc(c):
    return re.sub(r'([:./\[\]])', r'\\\1', c)


def rule(c):
    m = re.fullmatch
    out = None
    if c in ('flex', 'inline-flex', 'block', 'inline-block', 'hidden', 'grid'):
        out = f'display: {c if c != "hidden" else "none"}'
    elif c in ('flex-col', 'flex-row', 'flex-wrap', 'flex-nowrap', 'flex-1', 'shrink-0', 'grow'):
        out = {'flex-col': 'flex-direction: column', 'flex-row': 'flex-direction: row',
               'flex-wrap': 'flex-wrap: wrap', 'flex-nowrap': 'flex-wrap: nowrap',
               'flex-1': 'flex: 1 1 0%', 'shrink-0': 'flex-shrink: 0', 'grow': 'flex-grow: 1'}[c]
    elif c.startswith('items-'):
        v = c[6:]
        out = f'align-items: { {"center": "center", "start": "flex-start", "end": "flex-end", "stretch": "stretch", "baseline": "baseline"}[v] }'
    elif c.startswith('justify-'):
        v = c[8:]
        out = f'justify-content: { {"center": "center", "between": "space-between", "start": "flex-start", "end": "flex-end", "around": "space-around"}[v] }'
    elif m(r'gap-(\d+)', c):
        out = f'gap: {SPACE[int(m(r"gap-(\d+)", c).group(1))]}'
    elif m(r'(p|px|py|pt|pb|pl|pr)-(\d+)', c):
        k, n = m(r'(p|px|py|pt|pb|pl|pr)-(\d+)', c).groups()
        v = SPACE[int(n)]
        out = {'p': f'padding: {v}', 'px': f'padding-left: {v}; padding-right: {v}',
               'py': f'padding-top: {v}; padding-bottom: {v}', 'pt': f'padding-top: {v}',
               'pb': f'padding-bottom: {v}', 'pl': f'padding-left: {v}', 'pr': f'padding-right: {v}'}[k]
    elif m(r'(m|mx|my|mt|mb|ml|mr)-(\d+|auto)', c):
        k, n = m(r'(m|mx|my|mt|mb|ml|mr)-(\d+|auto)', c).groups()
        v = 'auto' if n == 'auto' else SPACE[int(n)]
        out = {'m': f'margin: {v}', 'mx': f'margin-left: {v}; margin-right: {v}',
               'my': f'margin-top: {v}; margin-bottom: {v}', 'mt': f'margin-top: {v}',
               'mb': f'margin-bottom: {v}', 'ml': f'margin-left: {v}', 'mr': f'margin-right: {v}'}[k]
    elif m(r'w-(\S+)', c):
        out = f'width: {SIZES.get(m(r"w-(\S+)", c).group(1), "auto")}'
    elif m(r'h-(\S+)', c):
        out = f'height: {SIZES.get(m(r"h-(\S+)", c).group(1), "auto")}'
    elif c == 'w-full':
        out = 'width: 100%'
    elif c == 'h-full':
        out = 'height: 100%'
    elif c in ('absolute', 'relative', 'fixed', 'sticky', 'static'):
        out = f'position: {c}'
    elif c in ('inset-0',):
        out = 'inset: 0'
    elif m(r'(top|bottom|left|right)-(\d+|-\d+)', c):
        k, n = m(r'(top|bottom|left|right)-(\d+|-\d+)', c).groups()
        out = f'{k}: {SPACE.get(abs(int(n)), "0")}'
    elif c in ('overflow-hidden', 'overflow-y-auto', 'overflow-x-auto', 'overflow-auto', 'overflow-visible'):
        out = 'overflow: ' + c.split('-', 1)[1].replace('hidden', 'hidden').replace('y-auto', 'y auto').replace('x-auto', 'x auto').replace('auto', 'auto').replace('visible', 'visible')
    elif c == 'text-center':
        out = 'text-align: center'
    elif c == 'text-right':
        out = 'text-align: right'
    elif c in ('text-left',):
        out = 'text-align: left'
    elif m(r'text-(xs|sm|base|lg|xl|2xl|3xl|4xl)', c):
        sz, lh = TEXT[m(r'text-(xs|sm|base|lg|xl|2xl|3xl|4xl)', c).group(1)]
        out = f'font-size: {sz}; line-height: {lh}'
    elif c == 'font-bold':
        out = 'font-weight: 700'
    elif c == 'font-semibold':
        out = 'font-weight: 600'
    elif c == 'font-mono':
        out = 'font-family: var(--font-display)'
    elif m(r'rounded(-sm|-md|-lg|-xl|-2xl|-full)?', c):
        r = m(r'rounded(-sm|-md|-lg|-xl|-2xl|-full)?', c).group(1)
        key = (r or '-DEFAULT').lstrip('-')
        out = f'border-radius: {RADIUS.get(key, "0.25rem")}'
    elif m(r'border(-[0-9])?', c) or c == 'border':
        n = m(r'border(-([0-9]))?', c).group(2)
        out = f'border-width: {n or 1}px; border-style: solid'
    elif m(r'b(border|order-[trbl])-(\S+)', c):
        pass
    elif c in ('border-collapse',):
        out = 'border-collapse: collapse'
    elif m(r'bg-(\S+)', c):
        key = m(r'bg-(\S+)', c).group(1)
        if key in COLORS:
            out = f'background-color: {COLORS[key]}'
    elif m(r'text-(\S+)', c) and m(r'text-(\S+)', c).group(1) in COLORS:
        out = f'color: {COLORS[m(r"text-(\S+)", c).group(1)]}'
    elif c == 'cursor-pointer':
        out = 'cursor: pointer'
    elif c == 'cursor-crosshair':
        out = 'cursor: crosshair'
    elif c == 'truncate':
        out = 'overflow: hidden; text-overflow: ellipsis; white-space: nowrap'
    elif m(r'opacity-(\d+)', c):
        out = f'opacity: {int(m(r"opacity-(\d+)", c).group(1)) / 100}'
    elif c == 'transition':
        out = 'transition: all 150ms ease'
    return out


lines = ['/* tailwind-compat: utilities used by ferro-web (generated) */']
unknown = []
for c in classes:
    try:
        r = rule(c)
    except Exception:
        r = None
    if r:
        lines.append(f'.{esc(c)} {{ {r} }}')
    else:
        unknown.append(c)
open('/tmp/opencode/tailwind-compat.css', 'w').write('\n'.join(lines) + '\n')
print('generated rules:', len(lines) - 1)
print('unmapped (left to design system / manual):', ' '.join(unknown[:40]))
print('unmapped count:', len(unknown))
