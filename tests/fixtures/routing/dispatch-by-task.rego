package route

choices contains {"model": "local-command", "effort": "fixed"} if {
    input.issue.task == "eligible"
}

choices contains {"model": "unavailable", "effort": "fixed"} if {
    input.issue.task == "wait for capacity"
}
