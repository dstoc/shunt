-- TEMP triggers may access an attached database; ordinary schema triggers
-- cannot. The tracker is installed on the same instance connection that
-- makes a local reservation, applies recovery, or acknowledges a stop.
CREATE TEMP TRIGGER deployment_record_charge
AFTER INSERT ON main.runs
WHEN NEW.agent_launch_request IS NOT NULL
BEGIN
    INSERT INTO deployment_runner_charges
        (run_id,instance,runner_id,credential_generation,request_id,
         group_id,model,effort,execution_id,stop_pending,charged)
    SELECT NEW.id,b.instance_id,NEW.runner,NEW.runner_credential,
           NEW.agent_launch_request,NEW.capacity_group,
           json_extract(NEW.launch,'$.model'),json_extract(NEW.launch,'$.effort'),
           NEW.execution_id,NEW.stop_pending,((NEW.finish IS NULL AND NEW.recovery IS NULL) OR NEW.stop_pending)
    FROM main.deployment_instance_binding b
    WHERE b.singleton=1;
    SELECT CASE WHEN changes()<>1 THEN RAISE(ABORT,'invalid deployment reservation') END;
END;
CREATE TEMP TRIGGER deployment_update_charge
AFTER UPDATE OF execution_id,finish,recovery,stop_pending ON main.runs
WHEN NEW.agent_launch_request IS NOT NULL
BEGIN
    UPDATE deployment_runner_charges SET
        execution_id=NEW.execution_id,
        stop_pending=NEW.stop_pending,
        charged=((NEW.finish IS NULL AND NEW.recovery IS NULL) OR NEW.stop_pending)
    WHERE run_id=NEW.id
        AND instance=(SELECT instance_id FROM main.deployment_instance_binding WHERE singleton=1)
        AND runner_id=NEW.runner
        AND credential_generation=NEW.runner_credential;
    SELECT CASE WHEN changes()<>1 THEN RAISE(ABORT,'invalid deployment reservation') END;
END;
