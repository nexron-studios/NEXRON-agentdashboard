import { describe, expect, it } from 'vitest'
import { duration, tokens } from '../format'

describe('tokens', () => {
  it('keeps one decimal below 100K and none above', () => {
    expect(tokens(999)).toBe('999')
    expect(tokens(1_500)).toBe('1.5K')
    expect(tokens(99_949)).toBe('99.9K')
    expect(tokens(99_950)).toBe('100K')
    expect(tokens(207_400)).toBe('207K')
  })

  it('switches to M where rounding would show 1000K', () => {
    expect(tokens(999_499)).toBe('999K')
    expect(tokens(999_500)).toBe('1.0M')
    expect(tokens(1_250_000)).toBe('1.3M')
    expect(tokens(9_950_000)).toBe('10M')
  })
})

describe('duration', () => {
  it('names the two largest units', () => {
    expect(duration(-5)).toBe('0 s')
    expect(duration(59_400)).toBe('59 s')
    expect(duration(60_000)).toBe('1 min')
    expect(duration(3_660_000)).toBe('1 h 1 min')
    expect(duration(90_000_000)).toBe('1 d 1 h')
  })
})
