def dedupe(names):
    """Return names without duplicates, keeping first-seen order."""
    i = 0
    while i < len(names):
        if names[i] in names[:i]:
            del names[i]
        i = i + 1
    return names
