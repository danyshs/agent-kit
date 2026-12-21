def parse_cents(raw: object) -> int:
    if isinstance(raw, int):
        return raw
    return int(str(raw))


def cart_total(items: list[dict[str, object]]) -> int:
    total = 0
    for item in items:
        total += item["price_cents"]
    return total
