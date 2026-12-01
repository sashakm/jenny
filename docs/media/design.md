# Jenny design

The brand decisions for jenny: colours, the logo and how to use it. Fonts and the other
parts of the identity get their sections here as they are decided.

## Logo

| File | What it is | Use |
|---|---|---|
| [`Logo/jenny-logo.svg`](Logo/jenny-logo.svg) | the master, vector | anywhere it can be used: web pages, documentation, print |
| [`Logo/jenny-logo.png`](Logo/jenny-logo.png) | 1024 px wide, transparent | places that need a raster image |
| [`Logo/jenny-logo.ico`](Logo/jenny-logo.ico) | favicon: 16, 32, 48, 64, 128 and 256 px, the logo centred on a square transparent canvas | browser tabs, bookmarks, shortcuts |

The PNG and the ICO are rendered from the SVG; change the SVG and regenerate them, never
edit them by hand.

The logo shows a donkey's head inside a cog. Below the head, inside the ring, are
mountains and a path winding up them.

- **The donkey's head** is the most recognisable part and the focus of the logo. It
  keeps the soft, hand-drawn line of the original stamp.
- **The mountains and the path** are drawn as clean shapes: straight flanks with
  pointed peaks, a smooth path with crisp tips. They are cut out of the donkey shape, so
  the background shows through them.
- **The cog** is exact geometry: a ring with 18 evenly spaced teeth, open at the top
  where the ears pass through.

The logo has two flat colours on a transparent background. There are no gradients,
outlines or shadows.

- **The donkey** is always Jenny Lilac: the head and ears, and everything inside the ring
  around the mountains and the path.
- **The cog** is always Cog Blue.

Don't recolour one part without the other, add a third colour, or swap the two.

## Colour scheme

Both colours are pastel: light and soft rather than saturated.

| Name | Role | Hex | RGB | HSL |
|---|---|---|---|---|
| **Jenny Lilac** | the donkey; the primary brand colour | `#DBBADE` | 219, 186, 222 | 295°, 35 %, 80 % |
| **Cog Blue** | the cog; the secondary brand colour | `#B3D4F0` | 179, 212, 240 | 208°, 67 %, 82 % |

Jenny Lilac is a pinkish lilac. Cog Blue is a light sky blue.

```css
:root {
  --jenny-lilac: #dbbade;
  --jenny-cog-blue: #b3d4f0;
}
```

### Contrast

WCAG 2.x contrast ratios:

| Pair | Ratio |
|---|---|
| Jenny Lilac on white | 1.74 : 1 |
| Cog Blue on white | 1.54 : 1 |
| Jenny Lilac on `#1B1F23` (near-black) | 9.54 : 1 |
| Cog Blue on `#1B1F23` | 10.73 : 1 |
| Jenny Lilac against Cog Blue | 1.12 : 1 |

What this means in practice:

- **The logo works on light and dark backgrounds.** On white it reads softly. On dark
  backgrounds it is bright and crisp.
- **Neither colour is for text.** On white both are far below the 4.5 : 1 that body text
  needs. Set text in a dark neutral, and use the brand colours for the logo, accents,
  borders and fills behind dark text.
- **The two colours differ in hue, not in lightness.** The donkey and the cog are nearly
  equally light (1.12 : 1), so they stay apart through hue (lilac against blue) and the
  transparent gap between them. Don't place the logo on a mid-tone lilac or blue
  background, and don't use it in greyscale. If a one-colour version is needed, use a
  single colour for the whole logo.

## Fonts

To be decided.

## Other decisions

To be decided: clear space and minimum size for the logo, supporting neutrals and any
accent colours, illustration and diagram style.
