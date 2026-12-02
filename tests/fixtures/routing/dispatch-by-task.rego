package route

choices contains input.runners[0].capabilities[0] if {
    input.issue.task == "eligible"
    input.issue.workflow_state == "implement"
    input.runners[0].free_slots == 1
}

choices contains {"model": "unavailable", "effort": "fixed"} if {
    input.issue.task == "wait for capacity"
}
